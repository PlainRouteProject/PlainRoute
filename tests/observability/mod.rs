use super::*;
fn status(res: &Message, code: u16) {
    assert!(
        res.first_line.contains(&format!(" {code} ")),
        "{}",
        res.first_line
    );
}
#[test]
fn tracing_on_both_hops_and_json_does_not_log_queries() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut p = Proxy::start(
        listener.local_addr().unwrap().port(),
        "request_id on\nlog_format json\naccess_log proxy.log\n",
    );
    let worker = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let req = read_message(&mut BufReader::new(&s));
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\nX-Request-ID: origin\r\n\r\nok").unwrap();
        req.headers["x-request-id"].clone()
    });
    let r = send(
        &mut connect(p.port),
        "GET /data?redact=private HTTP/1.1\r\nHost: example.test\r\nX-Request-ID: external\r\n\r\n",
    );
    let id = worker.join().unwrap();
    assert_eq!(id.len(), 32);
    assert_eq!(r.headers["x-request-id"], id);
    p.control("stop", true);
    p.wait_for_exit();
    let line = fs::read_to_string(p.directory.path().join("proxy.log")).unwrap();
    assert!(!line.contains("private"));
    let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(v["request_id"], id);
    assert_eq!(v["status"], 200);
    assert_eq!(v["path"], "/data");
}

#[test]
fn metrics_ids_and_static_cache_are_scoped_across_reload() {
    let cfg = "request_id on\ncache 60s\nmetrics /metrics\nhealth /health\nready /ready\nsite example.test alias.test {\n static www\n}\nsite * {\n static www\n}";
    let proxy = Proxy::with_files(cfg, |d| {
        fs::create_dir(d.join("www")).unwrap();
        fs::write(d.join("www/index.html"), "hello").unwrap();
    });
    let mut c = connect(proxy.port);
    let a = get(&mut c, "/");
    let b = get(&mut c, "/");
    assert!(b.headers.contains_key("age"));
    assert_ne!(a.headers["x-request-id"], b.headers["x-request-id"]);
    let bad = get(&mut c, "/missing");
    assert_ne!(bad.headers["x-request-id"], b.headers["x-request-id"]);
    let _ = send(&mut c, "GET / HTTP/1.1\r\nHost: unknown.test\r\n\r\n");
    proxy.rewrite(0, cfg);
    proxy.control("reload", true);
    let metrics = String::from_utf8(get(&mut c, "/metrics").body).unwrap();
    assert!(
        metrics.contains("plainroute_site_requests_total{site=\"example.test\",status=\"200\"} 2"),
        "{metrics}"
    );
    assert!(
        metrics.contains("plainroute_site_request_duration_seconds_count{site=\"example.test\"} 3")
    );
    assert!(metrics.contains("site=\"*\""));
    assert!(!metrics.contains("unknown.test"));
    assert_eq!(get(&mut c, "/health").body, b"ok\n");
    status(&get(&mut c, "/ready"), 200);
    status(
        &send(
            &mut c,
            "POST /health HTTP/1.1\r\nHost: example.test\r\nContent-Length: 0\r\n\r\n",
        ),
        405,
    );
}
#[test]
fn rotation_keeps_bounded_complete_lines_across_reload() {
    let cfg = "log_format method path status\nlog_rotate 15B keep 2\nsite example.test {\naccess_log a.log\nerror_log e.log\nstatic site\n}";
    let mut p = Proxy::with_files(cfg, |dir| fs::create_dir(dir.join("site")).unwrap());
    for i in 1..=5 {
        status(&get(&mut connect(p.port), &format!("/p{i}?secret")), 404);
        if i == 3 {
            p.control("reload", true);
        }
    }
    p.control("stop", true);
    p.wait_for_exit();
    for file in ["a.log", "e.log"] {
        for (suffix, i) in [("", 5), (".1", 4), (".2", 3)] {
            let s = fs::read_to_string(p.directory.path().join(format!("{file}{suffix}"))).unwrap();
            assert_eq!(s.trim(), format!("GET /p{i} 404"));
        }
        assert!(!p.directory.path().join(format!("{file}.3")).exists());
    }
}
#[test]
fn readiness_follows_pool_and_rejects_bad_options() {
    let origin = TestServer::start("up", 503);
    let cfg = format!(
        "health /live\nready /ready\npool test {{\nserver http://127.0.0.1:{}\nhealth /ready every 70ms timeout 1s\n}}\nroute * / -> test",
        origin.port
    );
    let p = Proxy::with_routes(&cfg);
    let mut c = connect(p.port);
    status(&get(&mut c, "/live"), 200);
    status(&get(&mut c, "/ready"), 503);
    origin.health.store(200, Ordering::Relaxed);
    p.wait_for_health(origin.port, "healthy", 1);
    status(&get(&mut c, "/ready"), 200);
    for bad in [
        "log_rotate 0B keep 0",
        "log_format password",
        "request_id 1",
        "health /live",
        "metrics /ready",
        "upstream_idle 0",
    ] {
        p.rewrite(0, &format!("{bad}\n{cfg}"));
        p.control("check", false);
    }
}

#[test]
fn route_index_preserves_longest_prefix_and_host_isolation() {
    let conf = "route * / -> static fallback\nroute legacy.test /api -> static api\nsite example.test alias.test {\n route /app -> static app\n route /app/long -> static long\n}";
    let proxy = Proxy::with_files(conf, |dir| {
        for (folder, path) in [
            ("fallback", "other"),
            ("api", "path"),
            ("app", "path"),
            ("long", "path"),
        ] {
            fs::create_dir(dir.join(folder)).unwrap();
            fs::write(dir.join(folder).join(path), folder).unwrap();
        }
    });
    let mut client = connect(proxy.port);
    for (host, path, expected) in [
        ("legacy.test", "/other", "fallback"),
        ("LeGaCy.test:82", "/api/path", "api"),
        ("EXAMPLE.TEST", "/app/path", "app"),
        ("alias.test", "/app/long/path", "long"),
    ] {
        assert_eq!(
            send(
                &mut client,
                &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")
            )
            .body,
            expected.as_bytes()
        );
    }
    status(&get(&mut client, "/other"), 404);
}

#[test]
fn logging_and_connection_pool_settings_validate_on_reload() {
    let server = TestServer::start("ok", 200);
    let mut proxy = Proxy::start(server.port, "upstream_idle 64\n");
    let route = format!("route example.test / -> http://127.0.0.1:{}", server.port);
    proxy.rewrite(0, &format!("upstream_idle 32\n{route}"));
    assert!(
        proxy
            .control("reload", false)
            .contains("requires a restart")
    );
    proxy.rewrite(0,"log_rotate 1MiB keep 2\naccess_log output\nsite example.test {\n error_log ./output.1\n proxy http://127.0.0.1:3000\n}");
    assert!(proxy.control("check", false).contains("rotated backup"));
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"ok");
    let res = send(
        &mut connect(proxy.port),
        "GET / HTTP/1.1\r\nHost: example.test\r\nHost: second.test\r\n\r\n",
    );
    status(&res, 400);
    proxy.control("stop", true);
    proxy.wait_for_exit();
}
