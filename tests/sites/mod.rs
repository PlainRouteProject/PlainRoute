use super::*;

#[test]
fn sites_choose_their_own_redirect_and_body_limit() {
    let proxy = Proxy::with_routes(
        "limit body 4B\nsite a.test b.test {\n redirect https 301\n limit body unlimited\n proxy http://127.0.0.1:1\n}\nsite small.test {\nresponse_header X-Policy small\nlimit body 2B\nproxy http://127.0.0.1:1\n}",
    );
    for host in ["a.test", "b.test"] {
        let r = send(
            &mut connect(proxy.port),
            &format!("GET /p?q=2 HTTP/1.1\r\nHost: {host}:8080\r\n\r\n"),
        );
        assert!(r.first_line.contains(" 301 "));
        assert_eq!(r.headers["location"], format!("https://{host}/p?q=2"));
    }
    for (host, status) in [("small.test", 413), ("a.test", 301), ("unknown.test", 413)] {
        let r = send(
            &mut connect(proxy.port),
            &format!("POST / HTTP/1.1\r\nHost: {host}\r\nContent-Length: 5\r\n\r\nhello"),
        );
        assert!(r.first_line.contains(&format!(" {status} ")));
        if host == "small.test" {
            assert_eq!(r.headers["x-policy"], "small");
        }
    }
}

fn request(port: u16, host: &str, path: &str) -> Message {
    send(
        &mut connect(port),
        &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n"),
    )
}

#[test]
fn headers_are_scoped_rebuilt_and_overridden_on_the_wire() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = backend.local_addr().unwrap();
    let work = thread::spawn(move || {
        let mut messages = vec![];
        for _ in 0..2 {
            let (mut stream, _) = backend.accept().unwrap();
            messages.push(read_message(&mut BufReader::new(&stream)));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\nX-Old: old\r\nX-App: upstream\r\n\r\nok").unwrap();
        }
        messages
    });
    let proxy = Proxy::with_routes(&format!(
        "site api.test mirror.test {{
        proxy http://{addr}
        preserve_host on
        request_header X-Old -
        request_header X-Name from proxy
        response_header X-App edge
        response_header X-Old -
        rewrite /old -> /new
    }}
    site docs.test {{
        proxy http://{addr}
    }}"
    ));
    let mut client = connect(proxy.port);
    let response = send(
        &mut client,
        "GET /old/item?x=3 HTTP/1.1\r\nHost: mirror.test:8443\r\nX-Name: origin\r\nX-Old: client\r\nX-Real-IP: 192.0.2.1\r\nX-Forwarded-Port: 9999\r\nX-Forwarded-Proto: https\r\n\r\n",
    );
    assert_eq!(response.headers["x-app"], "edge");
    assert!(!response.headers.contains_key("x-old"));
    let second = send(&mut client, "GET /old HTTP/1.1\r\nHost: docs.test\r\n\r\n");
    assert_eq!(second.headers["x-app"], "upstream");
    assert_eq!(second.headers["x-old"], "old");
    let messages = work.join().unwrap();
    let req = &messages[0];
    assert!(req.first_line.starts_with("GET /new/item?x=3 "));
    assert_eq!(req.headers["host"], "mirror.test:8443");
    assert_eq!(req.headers["x-real-ip"], "127.0.0.1");
    assert_eq!(req.headers["x-forwarded-host"], "mirror.test:8443");
    assert_eq!(req.headers["x-forwarded-port"], proxy.port.to_string());
    assert_eq!(req.headers["x-forwarded-proto"], "http");
    assert_eq!(req.headers["x-name"], "from proxy");
    assert!(!req.headers.contains_key("x-old"));
    assert_eq!(messages[1].headers["host"], addr.to_string());
    assert!(!messages[1].headers.contains_key("x-name"));
    assert!(messages[1].first_line.starts_with("GET /old "));
}

#[test]
fn admission_and_timeouts_are_local_to_each_host() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = backend.local_addr().unwrap();
    let work = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = backend.accept().unwrap();
            let req = read_message(&mut BufReader::new(&stream));
            thread::sleep(Duration::from_millis(140));
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            assert_eq!(req.body, b"abc");
        }
    });
    let proxy = Proxy::with_routes(&format!(
        "limit body 1B
    timeout read 2s
    site a.test {{
        proxy http://{addr}
        limit body 3B
        timeout read 35ms
    }}
    site b.test {{
        proxy http://{addr}
        limit body unlimited
    }}"
    ));
    for (name, code) in [("a.test", 504), ("b.test", 200)] {
        let msg = send(
            &mut connect(proxy.port),
            &format!("POST / HTTP/1.1\r\nHost: {name}\r\nContent-Length: 3\r\n\r\nabc"),
        );
        assert!(
            msg.first_line.contains(&format!(" {code} ")),
            "{}",
            msg.first_line
        );
    }
    work.join().unwrap();
}

#[test]
fn per_site_chunked_limit_is_enforced() {
    let server = TestServer::start("ok", 200);
    let proxy = Proxy::with_routes(&format!(
        "site example.test {{\nlimit body 4B\nproxy http://127.0.0.1:{}\n}}",
        server.port
    ));
    let msg = send(
        &mut connect(proxy.port),
        "POST / HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n3\r\ncde\r\n0\r\n\r\n",
    );
    assert!(msg.first_line.contains(" 413 "), "{}", msg.first_line);
}

#[test]
fn site_logs_and_static_headers_survive_reload_but_do_not_leak() {
    let settings = "cache 10s
    site docs.test {
        static site
        response_header X-App docs
        access_log logs/a.log
        error_log logs/e.log
    }
    site other.test {
        route /only -> static site
    }
    site * {
        static site
        http_only on
    }";
    let mut proxy = Proxy::with_files(settings, |dir| {
        fs::create_dir(dir.join("site")).unwrap();
        fs::create_dir(dir.join("logs")).unwrap();
        fs::write(dir.join("site/index.html"), "static").unwrap();
    });
    for _ in 0..2 {
        let r = request(proxy.port, "docs.test", "/");
        assert_eq!(r.headers["x-app"], "docs");
        assert_eq!(r.body, b"static");
    }
    assert!(
        request(proxy.port, "docs.test", "/missing?secret=private")
            .first_line
            .contains(" 404 ")
    );
    assert!(
        request(proxy.port, "other.test", "/")
            .first_line
            .contains(" 404 ")
    );
    assert_eq!(request(proxy.port, "unknown.test", "/").body, b"static");
    proxy.rewrite(0, &settings.replace("logs/a.log", "missing/file"));
    proxy.control("reload", false);
    assert_eq!(
        request(proxy.port, "docs.test", "/").headers["x-app"],
        "docs"
    );
    proxy.rewrite(
        0,
        &settings
            .replace("logs/a.log", "logs/new.log")
            .replace("X-App docs", "X-App reloaded"),
    );
    proxy.control("reload", true);
    assert_eq!(
        request(proxy.port, "docs.test", "/").headers["x-app"],
        "reloaded"
    );
    proxy.control("stop", true);
    proxy.wait_for_exit();
    let log =
        |file: &str| fs::read_to_string(proxy.directory.path().join("logs").join(file)).unwrap();
    assert_eq!(log("a.log").lines().count(), 4);
    assert_eq!(log("new.log").lines().count(), 1);
    assert_eq!(log("e.log").lines().count(), 1);
    assert!(log("e.log").contains("status=404"));
    for f in ["a.log", "new.log", "e.log"] {
        assert!(!log(f).contains("private"));
        assert!(!log(f).contains("other.test"));
    }
}

#[test]
fn unknown_hosts_and_disabled_families_never_redirect() {
    let p = Proxy::with_routes(
        "site allowed.test {\n redirect https:8443 308\n proxy http://127.0.0.1:1\n}\nsite ipv6.test {\n ip ipv6\nredirect https\n proxy http://127.0.0.1:1\n}",
    );
    let res = request(p.port, "ALLOWED.test:80", "/a%2Fb?lang=fa&x=3");
    assert!(res.first_line.contains(" 308 "));
    assert_eq!(
        res.headers["location"],
        "https://allowed.test:8443/a%2Fb?lang=fa&x=3"
    );
    for name in [
        "unknown.test",
        "ipv6.test",
        "allowed.test:bad",
        "unexpected@allowed.test",
    ] {
        let r = request(p.port, name, "/x");
        assert!(!r.headers.contains_key("location"), "{name}");
        assert!(r.first_line.contains(" 404 ") || r.first_line.contains(" 400 "));
    }
}

#[test]
fn invalid_sites_and_unsafe_headers_cannot_replace_the_live_configuration() {
    let proxy = Proxy::with_routes("route * / -> http://127.0.0.1:1");
    for bad in [
        "limit body 0",
        "timeout read 0s",
        "limit body unlimited\nlimit body 3B",
        "timeout read 5s\ntimeout read 30s",
        "preserve_host maybe",
        "ip any",
        "response_header Transfer-Encoding chunked",
        "request_header Host example.test",
        "request_header X-Real-IP fake",
        "response_header X-One 1\nresponse_header x-one 2",
        "request_header X-Bad: test",
        "https auto wrong-mail",
        "request_header Connection close",
        "redirect https 200",
        "redirect https:0",
        "redirect / -> https://$host 301",
        "redirect /a -> /b\nredirect /b -> /a",
        "access_log missing/example.log",
        "route /files -> static . index ../secret",
        "route /files -> static . index",
        "route /files -> static . index bad\\path",
        "proxy static .",
    ] {
        proxy.rewrite(
            0,
            &format!("site a.test {{\n proxy http://127.0.0.1:1\n{bad}\n}}"),
        );
        let err = proxy.control("reload", false);
        assert!(err.contains("line"), "{bad}: {err}");
    }
    for bad in [
        "site * {\nredirect https\nproxy http://127.0.0.1:1\n}",
        "redirect /a -> /b\nsite a.test {\nredirect /b -> /a\nproxy http://127.0.0.1:1\n}",
        "site a.test {\nproxy http://127.0.0.1:1",
        "site bad/name {\nproxy http://127.0.0.1:1\n}",
        "site a.test A.TEST {\nproxy http://127.0.0.1:1\n}",
        "site a.test {\n}\n",
        "route a.test / -> http://127.0.0.1:1\nsite a.test {\nproxy http://127.0.0.1:1\n}",
    ] {
        proxy.rewrite(0, bad);
        proxy.control("check", false);
    }
}

#[test]
fn fallback_indexes_are_ordered_and_scoped_to_unknown_hosts() {
    let proxy = Proxy::with_files(
        "site * {\n static pages index index.html index.htm fallback.html\n http_only on\n}\nroute exact.test /assets -> static pages",
        |dir| {
            fs::create_dir(dir.join("pages")).unwrap();
            fs::write(dir.join("pages/fallback.html"), "third").unwrap();
        },
    );
    assert_eq!(request(proxy.port, "unknown.test", "/").body, b"third");
    fs::write(proxy.directory.path().join("pages/index.htm"), "second").unwrap();
    assert_eq!(request(proxy.port, "unknown.test", "/").body, b"second");
    assert!(
        request(proxy.port, "exact.test", "/")
            .first_line
            .contains(" 404 ")
    );
    assert!(
        request(proxy.port, "unknown.test", "/absent")
            .first_line
            .contains(" 404 ")
    );
}

#[test]
fn site_rewrites_override_global_rules_once_and_use_normalized_names() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = backend.local_addr().unwrap();
    let work = thread::spawn(move || {
        for path in ["/local", "/shared"] {
            let (mut stream, _) = backend.accept().unwrap();
            let req = read_message(&mut BufReader::new(&stream));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
            assert_eq!(req.headers["host"], "alias.test");
            assert_eq!(req.headers["x-forwarded-host"], "alias.test");
            assert_eq!(req.first_line.trim_end(), format!("GET {path} HTTP/1.1"));
        }
    });
    let proxy = Proxy::with_routes(&format!(
        "site main.test alias.test {{
        proxy http://{addr}
        preserve_host name
        rewrite /old -> /local
    }}
    rewrite /old -> /default
    rewrite /local -> /again
    rewrite /other -> /shared"
    ));
    for path in ["/old", "/other"] {
        assert_eq!(request(proxy.port, "ALIAS.test.:8080", path).body, b"ok");
    }
    work.join().unwrap();
}

#[test]
fn reload_changes_site_policy_on_a_kept_connection() {
    let config =
        "site example.test {\n redirect https 301\n limit body 1MiB\n proxy http://127.0.0.1:1\n}";
    let proxy = Proxy::with_routes(config);
    let mut client = connect(proxy.port);
    assert!(get(&mut client, "/").first_line.contains(" 301 "));
    proxy.rewrite(0, &config.replace("301", "308").replace("1MiB", "1B"));
    proxy.control("reload", true);
    assert!(get(&mut client, "/").first_line.contains(" 308 "));
    assert!(
        send(
            &mut client,
            "POST / HTTP/1.1\r\nHost: example.test\r\nContent-Length: 2\r\n\r\nab"
        )
        .first_line
        .contains(" 413 ")
    );
}
