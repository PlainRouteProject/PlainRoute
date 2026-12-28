use super::{Proxy, TestServer, connect, get, send};
use std::io::{Read, Write};
use std::time::Duration;

#[test]
fn body_limit_covers_declared_and_chunked_uploads() {
    let backend = TestServer::start("accepted", 200);
    let proxy = Proxy::start(backend.port, "limit body 4B\n");
    for (headers, body, expected) in [
        ("Content-Length: 4", "abcd", 200),
        ("Content-Length: 5", "", 413),
        (
            "Transfer-Encoding: chunked",
            "2\r\nab\r\n3\r\ncde\r\n0\r\n\r\n",
            413,
        ),
    ] {
        let response = send(
            &mut connect(proxy.port),
            &format!("POST / HTTP/1.1\r\nHost: example.test\r\n{headers}\r\n\r\n{body}"),
        );
        assert!(
            response.first_line.contains(&format!(" {expected} ")),
            "{}",
            response.first_line
        );
    }
}

#[test]
fn rate_uses_the_peer_and_resets_after_one_second() {
    let backend = TestServer::start("ok", 200);
    let proxy = Proxy::start(backend.port, "limit rate 2/s\n");
    let mut client = connect(proxy.port);
    for _ in 0..2 {
        assert_eq!(get(&mut client, "/").body, b"ok");
    }
    let r = send(
        &mut connect(proxy.port),
        "GET / HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-For: 192.0.2.1\r\n\r\n",
    );
    assert!(r.first_line.contains(" 429 "), "{}", r.first_line);
    std::thread::sleep(Duration::from_millis(1050));
    assert_eq!(get(&mut client, "/").body, b"ok");
}

#[test]
fn concurrent_connection_budget_is_shared() {
    let server = TestServer::start("ok", 200);
    let proxy = Proxy::start(server.port, "limit connections 1\nworkers 2\n");
    let mut a = connect(proxy.port);
    assert_eq!(get(&mut a, "/").body, b"ok");
    let mut b = connect(proxy.port).into_inner();
    let _ = b.write_all(b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n");
    let result = b.read(&mut [0]);
    assert!(
        matches!(result, Ok(0))
            || result.is_err_and(|e| matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ))
    );
    assert_eq!(get(&mut a, "/").body, b"ok");
    drop(a);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"ok");
}

#[test]
fn redirects_rewrites_and_metrics() {
    let backend = TestServer::start("ok", 200);
    let proxy = Proxy::with_routes(&format!(
        "metrics /metrics\nredirect /legacy -> /api 307\nrewrite /old -> /api\nroute * /api -> http://127.0.0.1:{}",
        backend.port
    ));
    let mut client = connect(proxy.port);
    let r = get(&mut client, "/legacy/a?q=1");
    assert!(r.first_line.contains(" 307 "));
    assert_eq!(r.headers["location"], "/api/a?q=1");
    assert_eq!(get(&mut client, "/old/items?q=1").body, b"ok");
    let report = get(&mut client, "/metrics");
    let report = String::from_utf8(report.body).unwrap();
    assert!(
        report.contains("plainroute_requests_total{status=\"307\"} 1"),
        "{report}"
    );
    assert!(
        report.contains("plainroute_request_duration_seconds_count 2"),
        "{report}"
    );
    assert!(get(&mut client, "/oldish").first_line.contains(" 404 "));
}

#[test]
fn metrics_follow_health_across_reload_and_are_off_by_default() {
    let backend = TestServer::start("origin", 200);
    let proxy = Proxy::start(backend.port, "");
    let mut client = connect(proxy.port);
    assert_eq!(get(&mut client, "/metrics").body, b"origin");
    let cfg = format!(
        "metrics /metrics\npool app {{\nserver http://127.0.0.1:{}\nhealth /ready every 100ms timeout 1s\n}}\nroute * / -> app",
        backend.port
    );
    proxy.rewrite(0, &cfg);
    proxy.control("reload", true);
    proxy.wait_for_health(backend.port, "healthy", 1);
    let read = |client: &mut std::io::BufReader<std::net::TcpStream>| {
        String::from_utf8(get(client, "/metrics").body).unwrap()
    };
    assert!(read(&mut client).contains("plainroute_upstreams{pool=\"app\",state=\"healthy\"} 1"));
    backend
        .health
        .store(503, std::sync::atomic::Ordering::Relaxed);
    proxy.wait_for_health(backend.port, "unhealthy", 1);
    proxy.control("reload", true);
    let metrics = read(&mut client);
    assert!(
        metrics.contains("plainroute_upstreams{pool=\"app\",state=\"unhealthy\"} 1"),
        "{metrics}"
    );
    assert!(
        metrics.contains("plainroute_requests_total{status=\"200\"} 1"),
        "{metrics}"
    );
}

#[test]
fn block_wins_over_allow_and_forwarded_headers() {
    let backend = TestServer::start("ok", 200);
    let proxy = Proxy::start(backend.port, "allow 127.0.0.0/8\nblock 127.0.0.1\n");
    let r = send(
        &mut connect(proxy.port),
        "GET / HTTP/1.1\r\nHost: example.test\r\nX-Real-IP: 127.0.0.2\r\n\r\n",
    );
    assert!(r.first_line.contains(" 403 "));
}
