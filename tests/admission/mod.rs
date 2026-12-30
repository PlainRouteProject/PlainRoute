use super::*;

const CLIENT: &str = "198.51.100.12";
const TRUST: &str = "trusted_proxy 127.0.0.1\ntrusted_proxy 10.0.0.0/8\nreal_ip X-Forwarded-For\n";

#[test]
fn trusted_hops_are_removed_before_policy_logging_and_forwarding() {
    let origin = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let proxy = Proxy::start(
        origin.local_addr().unwrap().port(),
        &format!("{TRUST}allow {CLIENT}\n"),
    );
    let mut client = connect(proxy.port);
    write!(client.get_mut(),
        "GET / HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-For: 192.0.2.1, {CLIENT}\r\nX-Forwarded-For: 10.0.1.2\r\nX-Real-IP: 192.0.2.1\r\n\r\n"
    ).unwrap();
    origin.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut stream = loop {
        match origin.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("missing upstream request {e}: {}", proxy.stderr()),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let request = read_message(&mut BufReader::new(&stream));
    assert_eq!(request.headers["x-forwarded-for"], CLIENT);
    assert_eq!(request.headers["x-real-ip"], CLIENT);
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .unwrap();
    assert!(read_message(&mut client).first_line.contains(" 200 "));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !proxy.stdout().contains(CLIENT) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(proxy.stdout().contains(CLIENT), "{}", proxy.stdout());
    for (forwarded, status) in [
        ("198.51.100.12, 192.0.2.1", 403),
        ("198.51.100.12, invalid, 10.0.0.1", 400),
    ] {
        let r = send(
            &mut connect(proxy.port),
            &format!(
                "GET / HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-For: {forwarded}\r\n\r\n"
            ),
        );
        assert!(
            r.first_line.contains(&format!(" {status} ")),
            "{}",
            r.first_line
        );
    }
}

#[test]
fn direct_peer_must_be_trusted_and_single_ip_header_is_explicit() {
    let origin = TestServer::start("ok", 200);
    let spoof = "GET / HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-For: 198.51.100.12\r\nX-Real-IP: 198.51.100.12\r\n\r\n";
    for (peer, status) in [("127.0.0.2", 403), ("127.0.0.1", 200)] {
        let proxy = Proxy::start(
            origin.port,
            &format!("trusted_proxy {peer}\nreal_ip X-Real-IP\nallow {CLIENT}\n"),
        );
        assert!(
            send(&mut connect(proxy.port), spoof)
                .first_line
                .contains(&format!(" {status} "))
        );
    }
}

fn static_site(dir: &std::path::Path) {
    fs::create_dir(dir.join("www")).unwrap();
    fs::write(dir.join("www/index.html"), "ok").unwrap();
}

#[test]
fn site_limit_counts_idle_sockets_and_aliases_once_across_reload() {
    let routes = "workers 2\nsite example.test alias.test {\nlimit connections 1\nstatic www\n}\nsite other.test {\nlimit connections 1\nstatic www\n}";
    let proxy = Proxy::with_files(routes, static_site);
    let mut held = connect(proxy.port);
    assert_eq!(get(&mut held, "/").body, b"ok");
    proxy.rewrite(0, routes);
    proxy.control("reload", true);
    let alias = "GET / HTTP/1.1\r\nHost: alias.test\r\n\r\n";
    assert_eq!(send(&mut held, alias).body, b"ok");
    let other = send(
        &mut connect(proxy.port),
        "GET / HTTP/1.1\r\nHost: other.test\r\n\r\n",
    );
    assert_eq!(other.body, b"ok");
    assert!(
        send(&mut connect(proxy.port), alias)
            .first_line
            .contains(" 503 ")
    );
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(2);
    while send(&mut connect(proxy.port), alias).body != b"ok" {
        assert!(
            Instant::now() < deadline,
            "site connection was never released"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn site_rate_counts_real_clients_per_site() {
    let routes = format!("{TRUST}site example.test alias.test {{\nlimit rate 1/s\nstatic www\n}}");
    let proxy = Proxy::with_files(&routes, static_site);
    for (host, ip, status) in [
        ("example.test", CLIENT, 200),
        ("alias.test", CLIENT, 429),
        ("alias.test", "192.0.2.1", 200),
    ] {
        let r = send(
            &mut connect(proxy.port),
            &format!("GET / HTTP/1.1\r\nHost: {host}\r\nX-Forwarded-For: {ip}\r\n\r\n"),
        );
        assert!(
            r.first_line.contains(&format!(" {status} ")),
            "{}",
            r.first_line
        );
    }
}

#[test]
fn overload_releases_budget_on_completion_and_preserves_it_on_reload() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let routes = format!(
        "workers 2\nlimit requests 1\nroute * / -> http://{}",
        backend.local_addr().unwrap()
    );
    let proxy = Proxy::with_routes(&routes);
    let mut client = connect(proxy.port);
    let mut held = begin_request(&backend, &mut client);
    proxy.rewrite(0, &routes);
    proxy.control("reload", true);
    assert!(
        get(&mut connect(proxy.port), "/")
            .first_line
            .contains(" 503 ")
    );
    held.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .unwrap();
    assert!(read_message(&mut client).first_line.contains(" 200 "));
    let mut next = begin_request(&backend, &mut client);
    next.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .unwrap();
    assert!(read_message(&mut client).first_line.contains(" 200 "));
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn memory_shedding_is_reversible() {
    let origin = TestServer::start("ok", 200);
    let proxy = Proxy::start(origin.port, "limit memory 1B\n");
    assert!(
        get(&mut connect(proxy.port), "/")
            .first_line
            .contains(" 503 ")
    );
    proxy.rewrite(
        0,
        &format!(
            "limit memory 4GB\nroute * / -> http://127.0.0.1:{}",
            origin.port
        ),
    );
    proxy.control("reload", true);
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"ok");
}

#[test]
fn bounded_headers_do_not_count_the_body() {
    let origin = TestServer::start("ok", 200);
    let proxy = Proxy::start(origin.port, "limit header 96B\n");
    let mut client = connect(proxy.port);
    let post = format!(
        "POST / HTTP/1.1\r\nHost: example.test\r\nContent-Length: 256\r\n\r\n{}",
        "x".repeat(256)
    );
    assert_eq!(send(&mut client, &post).body, b"ok");
    let large = format!(
        "GET / HTTP/1.1\r\nHost: example.test\r\nX-Fill: {}",
        "x".repeat(100)
    );
    assert!(send(&mut client, &large).first_line.contains(" 431 "));
}

#[test]
fn pipelined_input_cannot_skip_the_header_limit() {
    let proxy = Proxy::with_files(
        "limit header 96B\ntimeout header 2s\nsite example.test {\nstatic www\n}",
        static_site,
    );
    let mut client = connect(proxy.port);
    let first = "GET / HTTP/1.1\r\nHost: example.test\r\n\r\n";
    let oversized = format!(
        "GET / HTTP/1.1\r\nHost: example.test\r\nX-Long: {}\r\n\r\n",
        "a".repeat(100)
    );
    client
        .get_mut()
        .write_all(format!("{first}{oversized}").as_bytes())
        .unwrap();
    assert_eq!(read_message(&mut client).body, b"ok");
    // Pingora closes after the first response when the same read contains
    // extra requests. If TCP split them, the next request must receive 431.
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    assert!(response.is_empty() || response.starts_with(b"HTTP/1.1 431 "));
    assert!(
        send(&mut connect(proxy.port), &format!("{oversized}{first}"))
            .first_line
            .contains(" 431 ")
    );
}

#[test]
fn header_deadline_is_independent_of_idle_keepalive_and_upstream_time() {
    let origin = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let proxy = Proxy::start(
        origin.local_addr().unwrap().port(),
        "timeout header 150ms\ntimeout keepalive 300ms\n",
    );
    let mut slow = connect(proxy.port);
    slow.get_mut().write_all(b"GET / HTTP/1.1\r\nHo").unwrap();
    slow.get_mut()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(slow.read(&mut [0]).unwrap(), 0);
    let mut client = connect(proxy.port);
    let mut backend = begin_request(&origin, &mut client);
    thread::sleep(Duration::from_millis(350));
    backend
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .unwrap();
    assert!(read_message(&mut client).first_line.contains(" 200 "));
    client
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
}

#[tokio::test]
async fn h2c_reuses_a_single_site_slot_and_expires_when_idle() {
    let proxy = Proxy::with_files(
        "limit header 4KB\ntimeout header 2s\ntimeout keepalive 500ms\nsite example.test {\nlimit connections 1\nstatic www\n}",
        static_site,
    );
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", proxy.port))
        .await
        .unwrap();
    let (mut client, driver) = h2::client::handshake(tcp).await.unwrap();
    let connection = tokio::spawn(driver);
    for _ in 0..2 {
        let request = http::Request::builder()
            .uri("http://example.test/")
            .body(())
            .unwrap();
        let (response, _) = client.send_request(request, true).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(3), response)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        while let Some(data) = body.data().await {
            data.unwrap();
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(3), connection)
        .await
        .expect("HTTP/2 idle deadline did not close the socket");
    drop(client);
}

#[test]
fn workers_keep_serving_while_rules_reload_under_traffic() {
    let config = |suffix| {
        format!(
            "workers 2\nlimit connections 16\nlimit requests 16\nlimit header 4KB\ntimeout header 5s\nredirect /start -> /{suffix}\nroute * / -> http://127.0.0.1:1"
        )
    };
    let proxy = Proxy::with_routes(&config("old"));
    let port = proxy.port;
    let stop = AtomicBool::new(false);
    let (started, ready) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut client = connect(port);
                let mut response = get(&mut client, "/start");
                started.send(()).unwrap();
                let until = Instant::now() + Duration::from_secs(8);
                while !stop.load(Ordering::Acquire) && Instant::now() < until {
                    assert!(matches!(
                        response.headers["location"].as_str(),
                        "/old" | "/new"
                    ));
                    response = get(&mut client, "/start");
                }
            });
        }
        for _ in 0..4 {
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        for suffix in ["new", "old", "new"] {
            proxy.rewrite(0, &config(suffix));
            proxy.control("reload", true);
            assert_eq!(
                get(&mut connect(port), "/start").headers["location"],
                format!("/{suffix}")
            );
        }
        stop.store(true, Ordering::Release);
    });
}
