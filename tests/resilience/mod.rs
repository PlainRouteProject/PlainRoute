use super::*;

fn configs(port: u16, standby: u16, policy: &str) -> String {
    format!(
        "timeout connect 200ms\npool api {{\nserver http://127.0.0.1:{port}\nserver http://127.0.0.1:{standby}\n{policy}\n}}\nroute example.test / -> api"
    )
}

#[test]
fn retry_precedes_send_and_selects_a_different_server() {
    let b = TestServer::start("standby", 200);
    let unavailable = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = unavailable.local_addr().unwrap().port();
    let proxy = Proxy::with_routes(&configs(
        port,
        b.port,
        "retry 1\ncircuit_breaker 1 cooldown 30s",
    ));
    drop(unavailable);
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"standby");
    // The failed server remains excluded for unsafe methods and after a reload.
    proxy.control("reload", true);
    for _ in 0..3 {
        let response = send(
            &mut connect(proxy.port),
            "POST / HTTP/1.1\r\nHost: example.test\r\nContent-Length: 1\r\n\r\nx",
        );
        assert_eq!(response.body, b"standby");
    }
}

#[test]
fn retry_budget_counts_extra_attempts_and_never_reuses_a_failed_member() {
    let b = TestServer::start("standby", 200);
    for retries in 0..=2 {
        let first = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let second = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let proxy = Proxy::with_routes(&format!(
            "timeout connect 200ms\npool api {{\n\
             server http://{} weight 3\n\
             server http://{}\n\
             server http://127.0.0.1:{}\n\
             retry {retries}\n}}\nroute example.test / -> api",
            first.local_addr().unwrap(),
            second.local_addr().unwrap(),
            b.port
        ));
        drop((first, second));
        let response = get(&mut connect(proxy.port), "/");
        if retries == 2 {
            assert_eq!(response.body, b"standby");
        } else {
            assert!(
                response.first_line.contains(" 502 ") || response.first_line.contains(" 504 "),
                "{}",
                response.first_line
            );
        }
    }
}

#[test]
fn retry_does_not_replace_an_upstream_503_response() {
    let a = TestServer::start("primary", 503);
    let b = TestServer::start("standby", 200);
    let proxy = Proxy::with_routes(&configs(a.port, b.port, "retry 1"));
    let first = get(&mut connect(proxy.port), "/ready");
    assert!(first.first_line.contains(" 503 "), "{}", first.first_line);
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"standby");
}

#[test]
fn never_retry_writes_upgrades_or_gets_with_content() {
    let b = TestServer::start("standby", 200);
    for req in [
        "POST / HTTP/1.1\r\nContent-Length: 0\r\nHost: example.test\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: example.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: example.test\r\nContent-Length: 1\r\n\r\nx",
    ] {
        let unavailable = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = unavailable.local_addr().unwrap().port();
        let proxy = Proxy::with_routes(&configs(port, b.port, "retry 1"));
        drop(unavailable);
        let response = send(&mut connect(proxy.port), req);
        assert!(
            response.first_line.contains(" 502 ") || response.first_line.contains(" 504 "),
            "{}",
            response.first_line
        );
    }
}

#[test]
fn disconnect_after_sending_get_does_not_replay() {
    let b = TestServer::start("standby", 200);
    let a = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let proxy = Proxy::with_routes(&configs(a.local_addr().unwrap().port(), b.port, "retry 1"));
    let worker = thread::spawn(move || {
        let (stream, _) = a.accept().unwrap();
        let msg = read_message(&mut BufReader::new(stream));
        assert_eq!(msg.first_line.trim_end(), "GET / HTTP/1.1");
    });
    let response = get(&mut connect(proxy.port), "/");
    assert!(
        response.first_line.contains(" 502 "),
        "{}",
        response.first_line
    );
    worker.join().unwrap();
}

#[test]
fn passive_health_opens_recovers_and_works_with_active_checks() {
    let a = TestServer::start("active", 503);
    let config = format!(
        "pool api {{\n server http://127.0.0.1:{}\n circuit_breaker 2 cooldown 500ms\n}}\nroute example.test / -> api",
        a.port
    );
    let proxy = Proxy::with_routes(&config);
    // Serialize the exchanges on one socket. A separate connection can
    // reach a different worker before the preceding response is accounted.
    let mut client = connect(proxy.port);
    for _ in 0..2 {
        assert!(get(&mut client, "/ready").first_line.contains(" 503 "));
    }
    // Ordinary traffic gets 503 locally although the backend could serve it.
    assert!(get(&mut client, "/").first_line.contains(" 503 "));
    a.health.store(200, Ordering::Relaxed);
    let until = Instant::now() + Duration::from_secs(5);
    while get(&mut connect(proxy.port), "/").body != b"active" {
        assert!(Instant::now() < until, "{}", proxy.stderr());
        thread::sleep(Duration::from_millis(20));
    }
    proxy.rewrite(
        0,
        &config.replace(
            "circuit_breaker",
            "health /ready every 100ms timeout 100ms\n circuit_breaker",
        ),
    );
    proxy.control("reload", true);
    proxy.wait_for_health(a.port, "healthy", 1);
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"active");
}

#[test]
fn invalid_resilience_settings_do_not_replace_live_routes() {
    let a = TestServer::start("active", 200);
    let proxy = Proxy::start(a.port, "");
    for directive in [
        "retry 16",
        "retry 1\nretry 1",
        "circuit_breaker 0 cooldown 10s",
        "circuit_breaker 2 cooldown 0s",
        "dns_refresh 0s",
        "dns_refresh 99ms",
        "dns_refresh 86401s",
        "circuit_breaker 1 cooldown 86401s",
        "dns_refresh 10s\ndns_refresh 10s",
    ] {
        let config = format!(
            "pool api {{\nserver http://localhost:{}\n{directive}\n}}\nroute example.test / -> api",
            a.port
        );
        proxy.rewrite(0, &config);
        let err = proxy.control("reload", false);
        assert!(err.contains("line"), "{directive}: {err}");
    }
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"active");
}
