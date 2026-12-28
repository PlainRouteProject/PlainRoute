use super::*;

#[test]
fn sites_choose_their_own_redirect_and_body_limit() {
    let proxy = Proxy::with_routes(
        "limit body 4B\nsite a.test b.test {\n redirect https 301\n limit body unlimited\n proxy http://127.0.0.1:1\n}\nsite small.test {\nlimit body 2B\nproxy http://127.0.0.1:1\n}",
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
    }
}

fn request(port: u16, host: &str, path: &str) -> Message {
    send(
        &mut connect(port),
        &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n"),
    )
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
