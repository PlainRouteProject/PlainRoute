use super::*;
use bytes::{Buf, Bytes};
use std::net::UdpSocket;
use std::time::Duration;

#[tokio::test]
async fn quic_uses_the_same_routes_peer_limits_and_https_forwarding() {
    tokio::time::timeout(Duration::from_secs(12), exercise())
        .await
        .expect("QUIC stalled");
}

async fn exercise() {
    let pair = identity();
    let backend = TestServer::start("over quic", 200);
    let proxy = Proxy::with_files(
        &format!(
            "{TLS}\nhttp3 on\ncache 60s\nallow 127.0.0.1\nlimit body 2B\nsite example.test {{\n ip ipv4\n response_header X-Site quic\n limit body 4B\n rewrite /old -> /api\n route /api -> http://127.0.0.1:{}\n route /files -> static site\n}}",
            backend.port
        ),
        |dir| {
            install(dir, &pair);
            fs::create_dir(dir.join("site")).unwrap();
            fs::write(dir.join("site/index.html"), vec![b'x'; 150_000]).unwrap();
        },
    );
    let tcp = get(&mut https(proxy.port, &pair), "/api");
    assert_eq!(
        tcp.headers.get("alt-svc"),
        Some(&format!("h3=\":{}\"; ma=300", proxy.port)),
        "{}",
        proxy.stderr()
    );
    let mut roots = RootCertStore::empty();
    roots.add(pair.cert.der().clone()).unwrap();
    let mut tls = ClientConfig::builder_with_provider(
        rustls::crypto::CryptoProvider::get_default()
            .unwrap()
            .clone(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    client.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
    let conn = client
        .connect(([127, 0, 0, 1], proxy.port).into(), "example.test")
        .unwrap()
        .await
        .unwrap();
    let (mut driver, mut http) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let task = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
    for (path, body, status) in [
        ("/old/data?x=3", "", 200),
        ("/api", "test", 200),
        ("/api", "large", 413),
        ("/none", "", 404),
        ("/files/", "", 200),
        ("/files/", "", 200),
    ] {
        let request = http::Request::builder()
            .method(if body.is_empty() { "GET" } else { "POST" })
            .uri(format!("https://example.test{path}"))
            .header("content-length", body.len())
            .body(())
            .unwrap();
        let mut stream = http.send_request(request).await.unwrap();
        if !body.is_empty() {
            stream
                .send_data(Bytes::from_static(body.as_bytes()))
                .await
                .unwrap();
        }
        stream.finish().await.unwrap();
        let response = stream
            .recv_response()
            .await
            .unwrap_or_else(|e| panic!("{e}: {}", proxy.stderr()));
        assert_eq!(response.status(), status, "{path}: {}", proxy.stderr());
        assert_eq!(response.headers()["x-site"], "quic");
        let mut data = Vec::new();
        while let Some(mut buf) = stream.recv_data().await.unwrap() {
            data.extend_from_slice(&buf.copy_to_bytes(buf.remaining()));
        }
        if path == "/files/" {
            assert_eq!(data, vec![b'x'; 150_000]);
        } else if status == 200 {
            assert_eq!(data, b"over quic");
        }
    }
    let request = http::Request::builder()
        .uri("https://example.test/files/")
        .body(())
        .unwrap();
    let mut stream = http.send_request(request).await.unwrap();
    stream.finish().await.unwrap();
    assert!(
        stream
            .recv_response()
            .await
            .unwrap()
            .headers()
            .contains_key("age")
    );
    drop(http);
    task.abort();
}

#[test]
fn occupied_udp_port_keeps_https_and_does_not_advertise_http3() {
    let pair = identity();
    let backend = TestServer::start("tcp", 200);
    let proxy = start(&backend, &pair);
    let _occupied = UdpSocket::bind(("127.0.0.1", proxy.port)).unwrap();
    // Keep :0 to reuse the existing TCP socket on reload.
    proxy.rewrite(
        0,
        &format!(
            "{TLS}\nhttp3 on\nroute example.test / -> http://127.0.0.1:{}",
            backend.port
        ),
    );
    proxy.control("reload", true);
    let r = get(&mut https(proxy.port, &pair), "/");
    assert_eq!(r.body, b"tcp");
    assert!(!r.headers.contains_key("alt-svc"));
    assert!(proxy.stderr().contains("UDP"), "{}", proxy.stderr());
}
