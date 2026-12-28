use super::{Proxy, TestServer, connect, get, read_headers};
use std::io::{BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

mod grpc;
mod https;

#[test]
fn weighted_round_robin_keeps_exact_totals_and_skips_unhealthy_backends() {
    use std::sync::atomic::Ordering;
    let a = TestServer::start("a", 200);
    let b = TestServer::start("b", 200);
    let proxy = Proxy::with_routes(&format!(
        "pool api {{\nserver http://127.0.0.1:{} weight 3\nserver http://127.0.0.1:{}\nhealth /ready every 100ms\n}}\nroute * / -> api",
        a.port, b.port
    ));
    for port in [a.port, b.port] {
        proxy.wait_for_health(port, "healthy", 1);
    }
    let mut client = connect(proxy.port);
    let responses: Vec<_> = (0..8).map(|_| get(&mut client, "/").body).collect();
    assert_eq!(responses.iter().filter(|v| *v == b"a").count(), 6);
    assert_eq!(responses.iter().filter(|v| *v == b"b").count(), 2);
    a.health.store(500, Ordering::Relaxed);
    proxy.wait_for_health(a.port, "unhealthy", 1);
    for _ in 0..4 {
        assert_eq!(get(&mut client, "/").body, b"b");
    }
    a.health.store(200, Ordering::Relaxed);
    proxy.wait_for_health(a.port, "healthy", 2);
    let restored: Vec<_> = (0..4).map(|_| get(&mut client, "/").body).collect();
    assert_eq!(restored.iter().filter(|v| *v == b"a").count(), 3);
}

#[test]
fn websocket_upgrade_carries_text_binary_and_close_in_both_directions() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = Proxy::start(backend.local_addr().unwrap().port(), "");
    let frames: [(u8, &[u8]); 3] = [
        (0x81, b"hello"),
        (0x82, &[0x01, 0xff, 0]),
        (0x88, &[0x03, 0xe8]),
    ];
    let mask = [0x37, 0xfa, 0x21, 0x3d];
    let server = thread::spawn(move || {
        let (stream, _) = backend.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let (_, headers) = read_headers(&mut reader);
        assert!(headers["connection"].eq_ignore_ascii_case("upgrade"));
        assert!(headers["upgrade"].eq_ignore_ascii_case("websocket"));
        assert_eq!(headers["sec-websocket-key"], "dGhlIHNhbXBsZSBub25jZQ==");
        reader.get_mut().write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n").unwrap();
        for (opcode, expected) in frames {
            let mut prefix = [0; 6];
            reader.read_exact(&mut prefix).unwrap();
            assert_eq!(prefix[..2], [opcode, expected.len() as u8 | 0x80]);
            assert_eq!(prefix[2..], mask);
            let mut payload = vec![0; expected.len()];
            reader.read_exact(&mut payload).unwrap();
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            assert_eq!(payload, expected);
            reader
                .get_mut()
                .write_all(&[opcode, expected.len() as u8])
                .unwrap();
            reader.get_mut().write_all(&payload).unwrap();
        }
    });
    let mut client = connect(proxy.port);
    client.get_mut().write_all(b"GET /chat HTTP/1.1\r\nHost: example.test\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").unwrap();
    let (line, headers) = read_headers(&mut client);
    assert!(line.starts_with("HTTP/1.1 101 "), "{line}");
    assert_eq!(
        headers["sec-websocket-accept"],
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
    for (opcode, data) in frames {
        let mut frame = vec![opcode, data.len() as u8 | 0x80];
        frame.extend(mask);
        frame.extend(data.iter().enumerate().map(|(i, b)| *b ^ mask[i % 4]));
        client.get_mut().write_all(&frame).unwrap();
        let mut echoed = vec![0; data.len() + 2];
        client.read_exact(&mut echoed).unwrap();
        assert_eq!(echoed[..2], [opcode, data.len() as u8]);
        assert_eq!(&echoed[2..], data);
    }
    server.join().unwrap();
}

#[test]
fn least_connections_avoids_busy_server_across_client_connections() {
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let idle = TestServer::start("idle", 200);
    let proxy = Proxy::with_routes(&format!(
        "pool app {{\nbalance least_connections\nserver http://{}\nserver http://127.0.0.1:{}\n}}\nroute * / -> app",
        busy.local_addr().unwrap(),
        idle.port
    ));
    let mut pending = connect(proxy.port);
    pending
        .get_mut()
        .write_all(b"GET /pending HTTP/1.1\r\nHost: example.test\r\n\r\n")
        .unwrap();
    busy.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let socket = loop {
        match busy.accept() {
            Ok((socket, _)) => break socket,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("missing pending request: {e}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut held = BufReader::new(socket);
    assert!(read_headers(&mut held).0.starts_with("GET /pending "));
    let mut another = connect(proxy.port);
    for _ in 0..4 {
        assert_eq!(get(&mut another, "/").body, b"idle");
    }
    held.get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone")
        .unwrap();
    assert_eq!(super::read_message(&mut pending).body, b"done");
}
