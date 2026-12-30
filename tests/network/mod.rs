use super::*;
use std::net::{Shutdown, SocketAddr, UdpSocket};

fn address(proxy: &Proxy, protocol: &str) -> SocketAddr {
    let prefix = format!("plainroute {protocol} listening on ");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(addr) = proxy
            .stdout()
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
        {
            return addr.parse().unwrap();
        }
        assert!(Instant::now() < deadline, "{}", proxy.stderr());
        thread::sleep(Duration::from_millis(10));
    }
}

fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("no connection: {e}"),
        }
    }
}

fn streams(tcp: SocketAddr, udp: SocketAddr) -> String {
    format!(
        "route * / -> http://{tcp}\ntcp 127.0.0.1:0 {{\nproxy {tcp}\ntimeout idle 10s\nlimit connections 8\n}}\nudp 127.0.0.1:0 {{\nproxy {udp}\ntimeout idle 10s\n}}"
    )
}

#[test]
fn tcp_half_close_and_sessions_survive_reload_with_udp() {
    let first = TcpListener::bind("127.0.0.1:0").unwrap();
    let next = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = UdpSocket::bind("127.0.0.1:0").unwrap();
    origin
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let udp = origin.local_addr().unwrap();
    let proxy = Proxy::with_routes(&streams(first.local_addr().unwrap(), udp));
    let tcp_listener = address(&proxy, "tcp");
    let udp_listener = address(&proxy, "udp");
    let mut existing = connect(tcp_listener.port());
    let mut backend = accept(&first);
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let exchange = |message: &[u8]| {
        client.send_to(message, udp_listener).unwrap();
        let mut buf = [0; 512];
        let (size, from) = origin.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..size], message);
        origin.send_to(message, from).unwrap();
        let (size, peer) = client.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..size], message);
        assert_eq!(peer, udp_listener);
        from
    };
    let addr = exchange(b"\x00\xFFdatagram");
    let changed = streams(next.local_addr().unwrap(), udp);
    let unavailable = UdpSocket::bind("127.0.0.1:0").unwrap();
    proxy.rewrite(
        0,
        &format!(
            "{changed}\nudp {} {{\nproxy {udp}\n}}",
            unavailable.local_addr().unwrap()
        ),
    );
    proxy.control("reload", false);
    assert_eq!(exchange(b"same"), addr);
    let _c = connect(tcp_listener.port());
    let _first = accept(&first);
    proxy.rewrite(0, &changed);
    proxy.control("reload", true);
    let mut replacement = connect(tcp_listener.port());
    accept(&next).write_all(b"new").unwrap();
    let mut buf = [0; 3];
    replacement.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"new");
    existing.get_mut().write_all(b"old").unwrap();
    existing.get_ref().shutdown(Shutdown::Write).unwrap();
    backend.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"old");
    assert_eq!(backend.read(&mut buf).unwrap(), 0);
    backend.write_all(b"ack").unwrap();
    existing.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ack");
    assert_eq!(exchange(b"reloaded"), addr);
}

#[test]
fn tcp_limits_and_stream_only_configuration() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = backend.local_addr().unwrap();
    let block = format!(
        "tcp 0 {{\nproxy {upstream}\ntimeout connect 5s\ntimeout idle 2s\nlimit connections 1\n}}"
    );
    let proxy = Proxy::with_routes(&format!("route * / -> http://{upstream}\n{block}"));
    let port = address(&proxy, "tcp").port();
    fs::write(proxy.directory.path().join("plainroute.conf"), &block).unwrap();
    proxy.control("check", true);
    let mut active = connect(port);
    let mut origin = accept(&backend);
    let mut second = connect(port);
    let mut buf = [0; 1];
    let closed = second.read(&mut buf);
    assert!(
        matches!(closed, Ok(0))
            || closed.is_err_and(|e| matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ))
    );
    origin.write_all(b"x").unwrap();
    active.read_exact(&mut buf).unwrap();
    assert_eq!(buf, [b'x']);
    assert_eq!(active.read(&mut buf).unwrap(), 0);
}

#[test]
fn checked_discovery_tracks_all_usable_addresses_and_validates_reloads() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let backend = thread::spawn(move || {
        while !done.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            // Winsock can inherit the listener's nonblocking mode.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let req = read_message(&mut BufReader::new(&stream));
            assert_eq!(req.headers["host"], format!("localhost:{port}"));
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nyes");
        }
    });
    let config = |kind: &str| {
        format!(
            "pool api {{\ndiscover {kind} http://localhost:{port} every 200ms\nhealth /ready every 100ms timeout 1s\nbalance least_connections\nretry 1\n}}\nroute * / -> api"
        )
    };
    let proxy = Proxy::with_routes(&config("dns"));
    for kind in ["dns", "docker"] {
        proxy.rewrite(0, &config(kind));
        proxy.control("reload", true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while get(&mut connect(proxy.port), "/").body != b"yes" {
            assert!(Instant::now() < deadline, "{}", proxy.stderr());
            thread::sleep(Duration::from_millis(20));
        }
    }
    for invalid in [
        "bogus",
        "dns http://a.test\ndns_refresh 10s\nserver",
        "dns http://127.0.0.1:80\nserver",
    ] {
        proxy.rewrite(0, &config(invalid));
        proxy.control("reload", false);
    }
    stop.store(true, Ordering::Relaxed);
    backend.join().unwrap();
}

#[test]
fn udp_replies_remain_isolated_and_the_listener_drops_excess_peers() {
    let origin = UdpSocket::bind("127.0.0.1:0").unwrap();
    origin
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let config = format!(
        "route * / -> http://127.0.0.1:3000\nudp 0 {{\nproxy {}\nlimit connections 2\n}}",
        origin.local_addr().unwrap()
    );
    let proxy = Proxy::with_routes(&config);
    let listener = address(&proxy, "udp");
    let mut buffer = [0; 20];
    let mut client = |data: &[u8]| {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket.send_to(data, listener).unwrap();
        let (size, from) = origin.recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..size], data);
        (socket, from)
    };
    let (a, peer_a) = client(b"first");
    let (b, peer_b) = client(b"second");
    assert_ne!(peer_a, peer_b);
    let c = UdpSocket::bind("127.0.0.1:0").unwrap();
    c.send_to(b"third", listener).unwrap();
    origin.send_to(b"two", peer_b).unwrap();
    origin.send_to(b"one", peer_a).unwrap();
    assert_eq!(a.recv_from(&mut buffer).unwrap(), (3, listener));
    assert_eq!(&buffer[..3], b"one");
    assert_eq!(b.recv_from(&mut buffer).unwrap(), (3, listener));
    assert_eq!(&buffer[..3], b"two");
    origin
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let err = origin.recv_from(&mut buffer).unwrap_err();
    assert!(matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ));
    for setting in [
        "limit connections 513",
        "limit connections 0",
        "timeout connect 1s",
        "timeout idle 0ms",
        "proxy 127.0.0.1:3000",
    ] {
        proxy.rewrite(0, &config.replace("limit connections 2", setting));
        proxy.control("reload", false);
    }
}

#[test]
fn tcp_drains_before_exit_with_only_stream_listeners() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = backend.local_addr().unwrap();
    let mut p = Proxy::with_routes(&format!(
        "route * / -> http://{upstream}\ntcp 0 {{\nproxy {upstream}\n}}"
    ));
    let mut client = connect(address(&p, "tcp").port());
    let mut origin = accept(&backend);
    fs::write(
        p.directory.path().join("plainroute.conf"),
        format!("tcp 0 {{\nproxy {upstream}\n}}\n"),
    )
    .unwrap();
    p.control("reload", true);
    p.control("stop", true);
    origin.write_all(b"drained").unwrap();
    origin.shutdown(Shutdown::Write).unwrap();
    client.get_ref().shutdown(Shutdown::Write).unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"drained");
    p.wait_for_exit();
}
