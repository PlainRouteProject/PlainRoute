use super::{Proxy, TestServer};
use bytes::Bytes;
use h2::{Reason, RecvStream, SendStream, client, server};
use http::{HeaderMap, Request, Response, Version};
use rustls::{ClientConfig, RootCertStore};
use std::fs;
use std::future::poll_fn;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

// Uncompressed gRPC messages with a length-prefixed protobuf string field.
const FIRST: &[u8] = &[0, 0, 0, 0, 3, 10, 1, b'a'];
const SECOND: &[u8] = &[0, 0, 0, 0, 3, 10, 1, b'b'];

async fn echo(
    req: Request<RecvStream>,
    mut responder: server::SendResponse<Bytes>,
    addr: std::net::SocketAddr,
    cancelled: mpsc::Sender<Reason>,
) {
    assert_eq!(req.version(), Version::HTTP_2);
    assert_eq!(req.uri().authority().unwrap().as_str(), addr.to_string());
    assert_eq!(req.headers()["x-forwarded-host"], "example.test");
    assert_eq!(req.headers()["x-forwarded-proto"], "https");
    assert_eq!(req.headers()["content-type"], "application/grpc");
    assert_eq!(req.headers()["te"], "trailers");
    assert_eq!(req.headers()["x-request-id"], "req-123");
    let response = Response::builder()
        .header("content-type", "application/grpc")
        .header("x-trace-id", "trace")
        .body(())
        .unwrap();
    let mut tx = responder.send_response(response, false).unwrap();
    let path = req.uri().path().to_owned();
    if path.ends_with("Cancel") {
        let reason = poll_fn(|cx| tx.poll_reset(cx)).await.unwrap();
        cancelled.send(reason).await.unwrap();
        return;
    }
    let mut input = req.into_body();
    while let Some(data) = input.data().await {
        let data = data.unwrap();
        input.flow_control().release_capacity(data.len()).unwrap();
        if !data.is_empty() && !path.ends_with("Error") {
            tx.send_data(data, false).unwrap();
        }
    }
    let mut trailers = HeaderMap::new();
    if path.ends_with("Error") {
        trailers.insert("grpc-status", "7".parse().unwrap());
        trailers.insert("grpc-message", "permission%20denied".parse().unwrap());
    } else {
        trailers.insert("grpc-status", "0".parse().unwrap());
    }
    tx.send_trailers(trailers).unwrap();
}

async fn start_rpc(
    sender: &client::SendRequest<Bytes>,
    method: &str,
    finish: bool,
) -> (SendStream<Bytes>, RecvStream) {
    let req = Request::post(format!("https://example.test/echo.Service/{method}"))
        .version(Version::HTTP_2)
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("x-request-id", "req-123")
        .body(())
        .unwrap();
    let (response, mut tx) = sender
        .clone()
        .ready()
        .await
        .unwrap()
        .send_request(req, false)
        .unwrap();
    tx.send_data(Bytes::from_static(FIRST), finish).unwrap();
    let response = response.await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-trace-id"], "trace");
    assert_eq!(response.headers()["content-type"], "application/grpc");
    (tx, response.into_body())
}

async fn message(body: &mut RecvStream, expected: &[u8]) {
    let mut bytes = Vec::new();
    while bytes.len() < expected.len() {
        let buf = body.data().await.unwrap().unwrap();
        body.flow_control().release_capacity(buf.len()).unwrap();
        bytes.extend_from_slice(&buf);
    }
    assert_eq!(bytes, expected);
}

async fn trailers(mut body: RecvStream) -> HeaderMap {
    while let Some(data) = body.data().await {
        assert!(data.unwrap().is_empty());
    }
    body.trailers()
        .await
        .unwrap()
        .expect("gRPC response trailers")
}

#[tokio::test]
async fn grpc_over_alpn_supports_multiplexed_unary_streaming_status_and_cancellation() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let (cancelled, mut resets) = mpsc::channel(1);
    let sockets = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&sockets);
    let backend = tokio::spawn(async move {
        loop {
            let (socket, _) = server.accept().await.unwrap();
            accepted.fetch_add(1, Ordering::Relaxed);
            let cancelled = cancelled.clone();
            tokio::spawn(async move {
                let mut h2 = server::handshake(socket).await.unwrap();
                while let Some(Ok((req, responder))) = h2.accept().await {
                    tokio::spawn(echo(req, responder, addr, cancelled.clone()));
                }
            });
        }
    });

    let pair = rcgen::generate_simple_self_signed(vec!["example.test".into()]).unwrap();
    let proxy = Proxy::with_files(
        &format!("tls cert.pem key.pem\nroute example.test / -> http://{addr} h2"),
        |dir| {
            fs::write(dir.join("cert.pem"), pair.cert.pem()).unwrap();
            fs::write(dir.join("key.pem"), pair.key_pair.serialize_pem()).unwrap();
        },
    );
    let mut roots = RootCertStore::empty();
    roots.add(pair.cert.der().clone()).unwrap();
    pingora::tls::install_default_crypto_provider();
    let provider = rustls::crypto::CryptoProvider::get_default().unwrap();
    let mut config = ClientConfig::builder_with_provider(Arc::clone(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let connector = TlsConnector::from(Arc::new(config));
    timeout(Duration::from_secs(12), async {
        let socket = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
        let tls = connector
            .connect("example.test".try_into().unwrap(), socket)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        let (sender, connection) = client::handshake(tls).await.unwrap();
        let driver = tokio::spawn(connection);

        // A message must arrive before the client closes its send side.
        let (mut tx, mut stream) = start_rpc(&sender, "Duplex", false).await;
        message(&mut stream, FIRST).await;
        let (_, mut unary) = start_rpc(&sender, "Unary", true).await;
        message(&mut unary, FIRST).await;
        assert_eq!(trailers(unary).await["grpc-status"], "0");
        assert_eq!(
            sockets.load(Ordering::Relaxed),
            1,
            "both streams must share an upstream connection"
        );
        tx.send_data(Bytes::from_static(SECOND), true).unwrap();
        message(&mut stream, SECOND).await;
        assert_eq!(trailers(stream).await["grpc-status"], "0");

        let (_, error) = start_rpc(&sender, "Error", true).await;
        let status = trailers(error).await;
        assert_eq!(status["grpc-status"], "7");
        assert_eq!(status["grpc-message"], "permission%20denied");

        let (mut tx, _stream) = start_rpc(&sender, "Cancel", false).await;
        tx.send_reset(Reason::CANCEL);
        assert_eq!(resets.recv().await, Some(Reason::CANCEL));
        driver.abort();
    })
    .await
    .unwrap_or_else(|_| panic!("gRPC timeout: {}", proxy.stderr()));
    backend.abort();
}

#[tokio::test]
async fn h2c_prior_knowledge_routes_by_authority_to_an_http11_backend() {
    let origin = TestServer::start("ok", 200);
    let proxy = Proxy::with_routes(&format!(
        "site example.test {{\nproxy http://127.0.0.1:{}\nresponse_header X-Example api\n}}",
        origin.port
    ));
    timeout(Duration::from_secs(8), async {
        let socket = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
        let (mut sender, connection) = client::handshake(socket).await.unwrap();
        let driver = tokio::spawn(connection);
        for (host, status) in [("example.test", 200), ("missing.test", 404)] {
            let request = Request::get(format!("http://{host}/scheme"))
                .version(Version::HTTP_2)
                .body(())
                .unwrap();
            let (response, _) = sender.send_request(request, true).unwrap();
            let mut response = response.await.unwrap();
            assert_eq!(response.status(), status);
            if status == 200 {
                assert_eq!(response.headers()["x-example"], "api");
                message(response.body_mut(), b"http").await;
            }
        }
        driver.abort();
    })
    .await
    .unwrap_or_else(|_| panic!("HTTP/2 timeout: {}", proxy.stderr()));
}
