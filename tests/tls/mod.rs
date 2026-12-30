use super::{Proxy, TestServer, connect, get, send};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::fs;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;

const TLS: &str = "tls cert.pem key.pem";

mod http3;
mod listeners;

pub(super) fn identity() -> CertifiedKey {
    generate_simple_self_signed(vec!["example.test".into()]).unwrap()
}

fn install(directory: &Path, pair: &CertifiedKey) {
    fs::write(directory.join("cert.pem"), pair.cert.pem()).unwrap();
    fs::write(directory.join("key.pem"), pair.key_pair.serialize_pem()).unwrap();
}

pub(super) fn start(server: &TestServer, pair: &CertifiedKey) -> Proxy {
    Proxy::with_files(
        &format!(
            "{TLS}\nroute example.test / -> http://127.0.0.1:{}",
            server.port
        ),
        |dir| install(dir, pair),
    )
}

pub(super) fn https(
    port: u16,
    pair: &CertifiedKey,
) -> BufReader<StreamOwned<ClientConnection, TcpStream>> {
    https_for(port, pair, "example.test", true)
}

fn https_for(
    port: u16,
    pair: &CertifiedKey,
    name: &'static str,
    send_sni: bool,
) -> BufReader<StreamOwned<ClientConnection, TcpStream>> {
    let mut roots = RootCertStore::empty();
    roots.add(pair.cert.der().clone()).unwrap();
    pingora::tls::install_default_crypto_provider();
    let provider = rustls::crypto::CryptoProvider::get_default().unwrap();
    let mut config = ClientConfig::builder_with_provider(Arc::clone(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.enable_sni = send_sni;
    let connection = ClientConnection::new(Arc::new(config), name.try_into().unwrap()).unwrap();
    BufReader::new(StreamOwned::new(connection, connect(port).into_inner()))
}

#[test]
fn serves_static_files_and_spa_routes_over_https() {
    let pair = identity();
    let proxy = Proxy::with_files(
        &format!("{TLS}\nroute example.test / -> static site spa"),
        |dir| {
            install(dir, &pair);
            fs::create_dir(dir.join("site")).unwrap();
            fs::write(dir.join("site/index.html"), "secure page").unwrap();
            fs::write(dir.join("site/data.json"), "{}").unwrap();
        },
    );
    let mut client = https(proxy.port, &pair);
    assert_eq!(get(&mut client, "/orders/42").body, b"secure page");
    let response = get(&mut client, "/data.json");
    assert_eq!(response.headers["content-type"], "application/json");
    assert_eq!(response.body, b"{}");
}

#[test]
fn terminates_https_and_rejects_plaintext() {
    let server = TestServer::start("ok", 200);
    let pair = identity();
    let proxy = start(&server, &pair);
    proxy.control("check", true);
    let mut plain = connect(proxy.port).into_inner();
    plain
        .write_all(b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n")
        .unwrap();
    let mut first = [0];
    match plain.read(&mut first) {
        Ok(0) => {}
        Ok(_) => assert_eq!(first[0], 21, "expected a TLS alert"),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset),
    }

    let mut client = https(proxy.port, &pair);
    let response = send(
        &mut client,
        "GET /scheme HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-Proto: http\r\nX-Forwarded-For: 192.0.2.1\r\n\r\n",
    );
    assert_eq!(response.body, b"https");
    assert_eq!(
        client.get_ref().conn.alpn_protocol(),
        Some(b"http/1.1".as_slice())
    );
    assert_eq!(get(&mut client, "/again").body, b"ok");
}

#[test]
fn reload_rotates_certificate_only_after_validation() {
    let server = TestServer::start("ok", 200);
    let original = identity();
    let replacement = identity();
    let proxy = start(&server, &original);
    let mut established = https(proxy.port, &original);
    assert_eq!(get(&mut established, "/").body, b"ok");

    fs::write(
        proxy.directory.path().join("cert.pem"),
        replacement.cert.pem(),
    )
    .unwrap();
    for command in ["check", "reload"] {
        let error = proxy.control(command, false);
        assert!(error.contains("line 2") && error.contains("TLS"), "{error}");
        assert!(!error.contains("PRIVATE KEY"));
    }
    assert_eq!(get(&mut https(proxy.port, &original), "/").body, b"ok");

    install(proxy.directory.path(), &replacement);
    proxy.control("reload", true);
    assert_eq!(get(&mut https(proxy.port, &replacement), "/").body, b"ok");
    assert_eq!(get(&mut established, "/scheme").body, b"https");
}

#[test]
fn bad_tls_files_and_directives_keep_http_running() {
    let server = TestServer::start("ok", 200);
    let proxy = Proxy::start(server.port, "");
    let route = format!("route example.test / -> http://127.0.0.1:{}", server.port);
    for (directive, expected) in [
        ("tls cert.pem", "line 2"),
        ("tls a b c", "line 2"),
        ("tls a b\ntls c d", "line 3: duplicate tls"),
        (TLS, "cert.pem"),
    ] {
        proxy.rewrite(0, &format!("{directive}\n{route}"));
        let error = proxy.control("reload", false);
        assert!(error.contains(expected), "{error}");
    }
    fs::write(proxy.directory.path().join("cert.pem"), "invalid").unwrap();
    assert!(proxy.control("check", false).contains("cert.pem"));
    let pair = identity();
    fs::write(proxy.directory.path().join("cert.pem"), pair.cert.pem()).unwrap();
    assert!(proxy.control("check", false).contains("key.pem"));
    fs::write(proxy.directory.path().join("key.pem"), "invalid").unwrap();
    assert!(proxy.control("reload", false).contains("key.pem"));
    assert_eq!(get(&mut connect(proxy.port), "/scheme").body, b"http");
}

#[test]
fn reload_switches_transport_on_the_same_port() {
    let server = TestServer::start("ok", 200);
    let pair = identity();
    let proxy = Proxy::start(server.port, "");
    let mut http_client = connect(proxy.port);
    assert_eq!(get(&mut http_client, "/scheme").body, b"http");
    let route = format!("route example.test / -> http://127.0.0.1:{}", server.port);
    install(proxy.directory.path(), &pair);
    proxy.rewrite(0, &format!("{TLS}\n{route}"));
    proxy.control("reload", true);
    assert!(
        get(&mut http_client, "/scheme")
            .first_line
            .contains(" 400 ")
    );
    let mut secure_client = https(proxy.port, &pair);
    assert_eq!(get(&mut secure_client, "/scheme").body, b"https");

    proxy.rewrite(0, &route);
    proxy.control("reload", true);
    assert_eq!(get(&mut connect(proxy.port), "/scheme").body, b"http");
    assert_eq!(get(&mut secure_client, "/scheme").body, b"https");
}

#[test]
fn stalled_handshake_does_not_block_requests_or_shutdown() {
    let server = TestServer::start("ok", 200);
    let pair = identity();
    let mut proxy = start(&server, &pair);
    let mut stalled = connect(proxy.port).into_inner();
    stalled.write_all(&[0x16, 0x03]).unwrap();
    assert_eq!(get(&mut https(proxy.port, &pair), "/").body, b"ok");
    proxy.control("stop", true);
    proxy.wait_for_exit();
}
