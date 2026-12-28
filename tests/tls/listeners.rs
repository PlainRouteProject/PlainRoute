use super::*;
use std::net::TcpListener;

#[test]
fn http_and_https_keep_their_ports_on_reload_and_survive_bind_failure() {
    let pair = identity();
    let server = TestServer::start("ok", 200);
    let route = format!("route example.test / -> http://127.0.0.1:{}", server.port);
    let config = format!("listen 127.0.0.1:0 https\n{TLS}\n{route}");
    let proxy = Proxy::with_files(&config, |dir| install(dir, &pair));
    let secure = proxy
        .stdout()
        .lines()
        .nth(1)
        .unwrap()
        .strip_prefix("plainroute listening on 127.0.0.1:")
        .unwrap()
        .parse()
        .unwrap();
    let verify = || {
        assert_eq!(get(&mut connect(proxy.port), "/scheme").body, b"http");
        assert_eq!(get(&mut https(secure, &pair), "/scheme").body, b"https");
    };
    verify();
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.rewrite(
        0,
        &format!("listen {} http\n{config}", busy.local_addr().unwrap()),
    );
    assert!(proxy.control("reload", false).contains("cannot listen"));
    verify();
    proxy.rewrite(0, &config);
    proxy.control("reload", true);
    verify();
    let target = format!("https://example.test:{secure}");
    proxy.rewrite(0, &format!("{config}\nredirect / -> {target}"));
    proxy.control("reload", true);
    let response = get(&mut connect(proxy.port), "/scheme?item=1");
    assert!(response.first_line.contains(" 308 "));
    assert_eq!(
        response.headers["location"],
        format!("{target}/scheme?item=1")
    );
    // HTTPS requests on the other port must not redirect back to themselves.
    assert_eq!(get(&mut https(secure, &pair), "/scheme").body, b"https");
    proxy.rewrite(0, &route);
    proxy.control("reload", true);
    assert_eq!(get(&mut connect(proxy.port), "/scheme").body, b"http");
    assert!(
        TcpStream::connect_timeout(
            &([127, 0, 0, 1], secure).into(),
            std::time::Duration::from_millis(150)
        )
        .is_err()
    );
}

fn install_named(directory: &Path, pair: &CertifiedKey) {
    fs::create_dir_all(directory.join("site")).unwrap();
    install(&directory.join("site"), pair);
}

#[test]
fn sni_rotates_only_one_cert_and_uses_default_for_unknown_or_missing_names() {
    let default =
        generate_simple_self_signed(vec!["example.test".into(), "other.test".into()]).unwrap();
    let named = identity();
    let server = TestServer::start("ok", 200);
    let config = format!(
        "sni EXAMPLE.test site/cert.pem site/key.pem\nroute example.test / -> http://127.0.0.1:{}",
        server.port
    );
    let proxy = Proxy::with_files(&format!("{TLS}\n{config}"), |dir| {
        install(dir, &default);
        install_named(dir, &named);
    });
    let verify = |pair: &CertifiedKey| {
        for (pair, name, sni) in [
            (pair, "example.test", true),
            (&default, "other.test", true),
            (&default, "example.test", false),
        ] {
            let mut client = https_for(proxy.port, pair, name, sni);
            assert_eq!(get(&mut client, "/scheme").body, b"https");
            assert_eq!(
                &client.get_ref().conn.peer_certificates().unwrap()[0],
                pair.cert.der()
            );
        }
    };
    verify(&named);
    let new = identity();
    install_named(proxy.directory.path(), &new);
    proxy.control("reload", true);
    verify(&new);
    proxy.rewrite(0, &config);
    proxy.control("reload", true);
    assert_eq!(get(&mut https(proxy.port, &new), "/").body, b"ok");
    for (name, sni) in [("other.test", true), ("example.test", false)] {
        let mut client = https_for(proxy.port, &default, name, sni).into_inner();
        assert!(client.conn.complete_io(&mut client.sock).is_err());
    }
}

#[test]
fn invalid_listener_sni_and_acme_changes_leave_http_running() {
    let server = TestServer::start("ok", 200);
    let proxy = Proxy::start(server.port, "");
    install(proxy.directory.path(), &identity());
    let route = format!("route example.test / -> http://127.0.0.1:{}", server.port);
    for (invalid, expected) in [
        (
            "listen 127.0.0.1:80\nlisten 127.0.0.1:80 https",
            "duplicate listen",
        ),
        ("listen 127.0.0.1:0 https", "requires"),
        ("listen 127.0.0.1:0 udp", "listen"),
        ("sni other.test cert.pem key.pem", "other.test"),
        (
            "sni example.test cert.pem key.pem\nsni EXAMPLE.TEST cert.pem key.pem",
            "duplicate sni",
        ),
        ("tls auto ../invalid admin@example.org", "domain"),
        ("tls auto example.org invalid", "email"),
    ] {
        proxy.rewrite(0, &format!("{invalid}\n{route}"));
        let err = proxy.control("reload", false);
        assert!(err.contains(expected), "{err}");
    }
    // check must neither order a public certificate nor write account keys.
    proxy.rewrite(
        0,
        &format!("tls auto example.org admin@example.org staging\n{route}"),
    );
    proxy.control("check", true);
    assert!(!proxy.directory.path().join(".plainroute-acme").exists());
    assert_eq!(get(&mut connect(proxy.port), "/scheme").body, b"http");
}

#[test]
fn named_site_redirects_aliases_then_serves_https_with_the_shared_certificate() {
    let pair =
        generate_simple_self_signed(vec!["example.test".into(), "alias.test".into()]).unwrap();
    let p = Proxy::with_files(
        "listen 127.0.0.1:0 https
    site example.test alias.test {
       https cert.pem key.pem
       response_header X-Site main
       static site
    }",
        |dir| {
            install(dir, &pair);
            fs::create_dir(dir.join("site")).unwrap();
            fs::write(dir.join("site/index.html"), "secure").unwrap();
        },
    );
    let port = p
        .stdout()
        .lines()
        .nth(1)
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    for host in ["example.test", "alias.test"] {
        let req = format!("GET /?a=2 HTTP/1.1\r\nHost: {host}\r\n\r\n");
        let redirect = send(&mut connect(p.port), &req);
        assert!(redirect.first_line.contains(" 301 "));
        assert_eq!(redirect.headers["location"], format!("https://{host}/?a=2"));
        assert_eq!(redirect.headers["x-site"], "main");
        let resp = send(&mut https_for(port, &pair, host, true), &req);
        assert_eq!(resp.body, b"secure");
    }
}
