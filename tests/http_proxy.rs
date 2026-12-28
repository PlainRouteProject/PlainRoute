use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

mod content;
mod policy;
mod protocols;
mod static_files;
mod tls;

static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

struct Proxy {
    child: Child,
    directory: PathBuf,
    port: u16,
}

impl Proxy {
    fn start(upstream_port: u16, directives: &str) -> Self {
        Self::with_routes(&format!(
            "{directives}route example.test / -> http://127.0.0.1:{upstream_port}\n"
        ))
    }

    fn with_routes(routes: &str) -> Self {
        Self::with_files(routes, |_| {})
    }

    fn with_files(routes: &str, setup: impl FnOnce(&std::path::Path)) -> Self {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("plainroute-test-{}-{id}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        setup(&directory);
        let config = directory.join("plainroute.conf");
        fs::write(&config, format!("listen 127.0.0.1:0\n{routes}")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_plainroute"))
            .arg("run")
            .arg(&config)
            .stdout(Stdio::from(
                File::create(directory.join("stdout.log")).unwrap(),
            ))
            .stderr(Stdio::from(
                File::create(directory.join("stderr.log")).unwrap(),
            ))
            .spawn()
            .unwrap();
        let mut proxy = Self {
            child,
            directory,
            port: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        // Let this child bind its own port. Reserving and releasing a port
        // in the parent allowed parallel tests to connect to the wrong proxy.
        loop {
            if let Some((line, _)) = proxy.stdout().split_once('\n')
                && let Some(port) = line
                    .trim_end()
                    .strip_prefix("plainroute listening on 127.0.0.1:")
            {
                proxy.port = port.parse().unwrap();
                assert_ne!(proxy.port, 0);
                return proxy;
            }
            if proxy.child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                panic!("Plainroute did not start: {}", proxy.stderr());
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn stdout(&self) -> String {
        fs::read_to_string(self.directory.join("stdout.log")).unwrap()
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.directory.join("stderr.log")).unwrap()
    }

    fn rewrite(&self, port: u16, routes: &str) {
        fs::write(
            self.directory.join("plainroute.conf"),
            format!("listen 127.0.0.1:{port}\n{routes}\n"),
        )
        .unwrap();
    }

    fn control(&self, command: &str, success: bool) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_plainroute"))
            .current_dir(&self.directory)
            .arg(command)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success, "{command}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    fn wait_for_exit(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "proxy exited with {status:?}: {}",
                    self.stderr()
                );
                return;
            }
            assert!(Instant::now() < deadline, "{}", self.stderr());
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_health(&self, port: u16, state: &str, count: usize) {
        let marker = format!("server=127.0.0.1:{port} state={state}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.stderr().matches(&marker).count() < count {
            assert!(
                Instant::now() < deadline,
                "missing {marker} in {}",
                self.stderr()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(self.directory.join("site"));
        for name in [
            "plainroute.conf",
            "stdout.log",
            "stderr.log",
            "cert.pem",
            "key.pem",
        ] {
            let _ = fs::remove_file(self.directory.join(name));
        }
        let _ = fs::remove_dir(&self.directory);
    }
}

struct Message {
    first_line: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_headers(reader: &mut impl BufRead) -> (String, HashMap<String, String>) {
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    assert!(
        !first_line.is_empty(),
        "connection closed before HTTP message"
    );
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').expect("valid HTTP header");
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    (first_line, headers)
}

fn read_message(reader: &mut impl BufRead) -> Message {
    let (first_line, headers) = read_headers(reader);
    let length = headers
        .get("content-length")
        .map(|value| value.parse::<usize>().unwrap())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    Message {
        first_line,
        headers,
        body,
    }
}

fn connect(port: u16) -> BufReader<TcpStream> {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    BufReader::new(stream)
}

fn send<S: Read + Write>(reader: &mut BufReader<S>, request: &str) -> Message {
    reader.get_mut().write_all(request.as_bytes()).unwrap();
    reader.get_mut().flush().unwrap();
    read_message(reader)
}

struct TestServer {
    port: u16,
    health: Arc<AtomicU16>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start(label: &'static str, initial_status: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let health = Arc::new(AtomicU16::new(initial_status));
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::clone(&health);
        let done = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            for connection in listener.incoming() {
                let mut stream = connection.unwrap();
                if done.load(Ordering::Relaxed) {
                    break;
                }
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let req = read_message(&mut BufReader::new(&mut stream));
                assert_eq!(req.headers["host"], format!("127.0.0.1:{port}"));
                let (code, body) = if req.first_line.starts_with("GET /ready ") {
                    let code = status.load(Ordering::Relaxed);
                    if code == 0 {
                        // Hold the probe open until the proxy's timeout closes it.
                        let mut byte = [0];
                        match stream.read(&mut byte) {
                            Ok(0) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
                            result => panic!("expected probe cancellation, got {result:?}"),
                        }
                        continue;
                    }
                    (code, "")
                } else {
                    assert_eq!(req.headers["x-forwarded-host"], "example.test");
                    if req.first_line.starts_with("GET /scheme ") {
                        assert_eq!(req.headers["x-forwarded-for"], "127.0.0.1");
                        (200, req.headers["x-forwarded-proto"].as_str())
                    } else {
                        (200, label)
                    }
                };
                let response = format!(
                    "HTTP/1.1 {code} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        Self {
            port,
            health,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.unwrap();
            }
        }
    }
}

fn pool_config(a: &TestServer, b: &TestServer, health: &str) -> String {
    format!(
        "pool api {{
            server http://127.0.0.1:{}
            server http://127.0.0.1:{}
            {health}
        }}
        route example.test / -> api
        route example.test /v2 -> api",
        a.port, b.port
    )
}

fn get<S: Read + Write>(client: &mut BufReader<S>, path: &str) -> Message {
    send(
        client,
        &format!("GET {path} HTTP/1.1\r\nHost: example.test\r\n\r\n"),
    )
}

#[test]
fn worker_count_is_validated_and_restart_only() {
    let server = TestServer::start("ok", 200);
    let proxy = Proxy::start(server.port, "workers 3\n");
    let route = format!("route example.test / -> http://127.0.0.1:{}", server.port);
    for bad in [
        "workers 0",
        "workers 257",
        "workers many",
        "workers 3\nworkers auto",
    ] {
        proxy.rewrite(0, &format!("{bad}\n{route}"));
        let err = proxy.control("check", false);
        assert!(err.contains("workers") && err.contains("line"), "{err}");
    }
    proxy.rewrite(0, &format!("workers 2\n{route}"));
    proxy.control("check", true);
    let err = proxy.control("reload", false);
    assert!(err.contains("restart"), "{err}");
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"ok");
    proxy.rewrite(0, &format!("workers 3\n{route}"));
    proxy.control("reload", true);
    proxy.rewrite(0, &format!("workers auto\n{route}"));
    proxy.control("check", true);
}

#[test]
fn workers_share_reload_and_flush_every_access_line_on_stop() {
    let a = TestServer::start("a", 200);
    let b = TestServer::start("b", 200);
    let mut proxy = Proxy::start(a.port, "workers 3\n");
    let mut clients: Vec<_> = (0..12).map(|_| connect(proxy.port)).collect();
    for client in &mut clients {
        assert_eq!(get(client, "/before").body, b"a");
    }
    proxy.rewrite(
        0,
        &format!(
            "workers 3\nroute example.test / -> http://127.0.0.1:{}",
            b.port
        ),
    );
    proxy.control("reload", true);
    for client in &mut clients {
        assert_eq!(get(client, "/after").body, b"b");
    }
    proxy.control("stop", true);
    proxy.wait_for_exit();
    let logs = proxy.stdout();
    for path in ["/before", "/after"] {
        let marker = format!("path=\"{path}\" status=200");
        assert_eq!(
            logs.lines()
                .filter(|l| l.starts_with("access method=GET ") && l.contains(&marker))
                .count(),
            12,
            "{logs}"
        );
    }
    assert!(!proxy.stderr().contains("shutdown timeout"));
}

#[test]
fn reload_updates_keepalive_and_rejects_bad_config() {
    let a = TestServer::start("a", 200);
    let b = TestServer::start("b", 200);
    let proxy = Proxy::start(a.port, "");
    let mut client = connect(proxy.port);
    assert_eq!(get(&mut client, "/").body, b"a");
    proxy.rewrite(0, "route example.test / -> missing");
    assert!(
        proxy
            .control("reload", false)
            .contains("line 2: unknown pool")
    );
    assert_eq!(get(&mut client, "/").body, b"a");
    proxy.rewrite(
        0,
        &format!("route example.test / -> http://127.0.0.1:{}", b.port),
    );
    proxy.control("reload", true);
    assert_eq!(get(&mut client, "/").body, b"b");
}

#[test]
fn auto_reload_survives_invalid_edits_and_can_turn_itself_off() {
    let a = TestServer::start("a", 200);
    let b = TestServer::start("b", 200);
    let proxy = Proxy::start(a.port, "reload auto\n");
    let mut client = connect(proxy.port);
    proxy.rewrite(0, "bad directive");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !proxy.stderr().contains("reload failed") {
        assert!(Instant::now() < deadline, "{}", proxy.stderr());
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(get(&mut client, "/").body, b"a");
    proxy.rewrite(
        0,
        &format!(
            "reload manual\nroute example.test / -> http://127.0.0.1:{}",
            b.port
        ),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while get(&mut client, "/").body != b"b" {
        assert!(Instant::now() < deadline, "{}", proxy.stderr());
        thread::sleep(Duration::from_millis(30));
    }
    proxy.rewrite(
        0,
        &format!("route example.test / -> http://127.0.0.1:{}", a.port),
    );
    thread::sleep(Duration::from_millis(1000));
    assert_eq!(get(&mut client, "/").body, b"b");
    proxy.control("reload", true);
    assert_eq!(get(&mut client, "/").body, b"a");
}

#[test]
fn reload_preserves_pool_health_rotation_and_checks_new_servers() {
    let a = TestServer::start("a", 200);
    let b = TestServer::start("b", 200);
    let c = TestServer::start("c", 503);
    let routes = pool_config(&a, &b, "health /ready every 30s");
    let proxy = Proxy::with_routes(&routes);
    proxy.wait_for_health(a.port, "healthy", 1);
    proxy.wait_for_health(b.port, "healthy", 1);
    let mut client = connect(proxy.port);
    assert_eq!(get(&mut client, "/").body, b"a");
    // A replacement checker would immediately mark both servers unavailable.
    a.health.store(503, Ordering::Relaxed);
    b.health.store(503, Ordering::Relaxed);
    proxy.rewrite(0, &format!("timeout read 4s\n{routes}"));
    proxy.control("reload", true);
    assert_eq!(get(&mut client, "/").body, b"b");
    assert_eq!(get(&mut client, "/").body, b"a");

    a.health.store(200, Ordering::Relaxed);
    proxy.rewrite(0, &pool_config(&a, &c, "health /ready every 30s"));
    proxy.control("reload", true);
    assert_eq!(get(&mut client, "/").body, b"a");
    proxy.wait_for_health(c.port, "unhealthy", 1);
    assert_eq!(get(&mut client, "/").body, b"a");
    // Let the test servers finish any in-flight probes before Proxy::drop kills the child.
    drop((a, b, c));
}

#[test]
fn reload_binds_new_listener_before_retiring_the_old_one() {
    let a = TestServer::start("a", 200);
    let b = TestServer::start("b", 200);
    let proxy = Proxy::start(a.port, "");
    let busy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let next = busy.local_addr().unwrap().port();
    proxy.rewrite(
        next,
        &format!("route example.test / -> http://127.0.0.1:{}", b.port),
    );
    assert!(proxy.control("reload", false).contains("cannot listen"));
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"a");
    drop(busy);
    proxy.control("reload", true);
    assert_eq!(get(&mut connect(next), "/").body, b"b");
    assert!(
        TcpStream::connect_timeout(
            &([127, 0, 0, 1], proxy.port).into(),
            Duration::from_millis(150)
        )
        .is_err()
    );
}

#[test]
fn reload_finishes_old_request_then_uses_new_route_on_same_connection() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let next = TestServer::start("new", 200);
    let proxy = Proxy::start(backend.local_addr().unwrap().port(), "");
    let mut client = connect(proxy.port);
    let mut old = begin_request(&backend, &mut client);
    proxy.rewrite(
        0,
        &format!("route example.test / -> http://127.0.0.1:{}", next.port),
    );
    proxy.control("reload", true);
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"new");
    old.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nold")
        .unwrap();
    assert_eq!(read_message(&mut client).body, b"old");
    assert_eq!(get(&mut client, "/").body, b"new");
}

fn begin_request(backend: &TcpListener, client: &mut BufReader<TcpStream>) -> TcpStream {
    client
        .get_mut()
        .write_all(b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n")
        .unwrap();
    backend.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match backend.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("upstream request not received: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    read_message(&mut BufReader::new(&mut stream));
    stream
}

#[test]
fn stop_bounds_a_stalled_request_and_closes_idle_connections() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut proxy = Proxy::start(
        backend.local_addr().unwrap().port(),
        "timeout shutdown 300ms\n",
    );
    let mut idle = connect(proxy.port);
    let mut client = connect(proxy.port);
    let _stalled = begin_request(&backend, &mut client);
    let started = Instant::now();
    proxy.control("stop", true);
    proxy.wait_for_exit();
    assert!(started.elapsed() >= Duration::from_millis(280));
    assert!(
        proxy.stderr().contains("shutdown timeout"),
        "{}",
        proxy.stderr()
    );
    assert!(!matches!(idle.read(&mut [0]), Ok(1)));
}

#[test]
fn stop_drains_an_active_request_with_an_invalid_file() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut proxy = Proxy::start(backend.local_addr().unwrap().port(), "");
    let mut client = connect(proxy.port);
    let mut upstream = begin_request(&backend, &mut client);
    proxy.rewrite(0, "broken");
    proxy.control("stop", true);
    assert!(proxy.child.try_wait().unwrap().is_none());
    assert!(
        TcpStream::connect_timeout(
            &([127, 0, 0, 1], proxy.port).into(),
            Duration::from_millis(150)
        )
        .is_err()
    );
    upstream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone")
        .unwrap();
    assert_eq!(read_message(&mut client).body, b"done");
    proxy.wait_for_exit();
    proxy.control("stop", false);
}

#[cfg(unix)]
#[test]
fn sigterm_drains_active_requests_and_closes_idle_connections() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut proxy = Proxy::start(backend.local_addr().unwrap().port(), "");
    let mut idle = connect(proxy.port);
    let mut client = connect(proxy.port);
    let mut upstream = begin_request(&backend, &mut client);

    kill(Pid::from_raw(proxy.child.id() as i32), Signal::SIGTERM).unwrap();
    // The idle connection must close while the pending response is still blocked.
    assert_eq!(idle.read(&mut [0]).unwrap(), 0);
    assert!(proxy.child.try_wait().unwrap().is_none());
    assert!(TcpStream::connect(("127.0.0.1", proxy.port)).is_err());
    upstream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone")
        .unwrap();
    assert_eq!(read_message(&mut client).body, b"done");
    proxy.wait_for_exit();
}

#[test]
fn round_robin_is_shared_across_routes_and_keepalive_requests() {
    let a = TestServer::start("a", 503);
    let b = TestServer::start("b", 503);
    let proxy = Proxy::with_routes(&pool_config(&a, &b, ""));
    let mut client = connect(proxy.port);
    for (path, expected) in [("/", "a"), ("/v2", "b"), ("/v2", "a"), ("/", "b")] {
        let response = get(&mut client, path);
        assert!(response.first_line.contains(" 200 "));
        assert_eq!(response.body, expected.as_bytes());
    }
}

#[test]
fn checks_remove_failed_servers_and_restore_them_without_client_traffic() {
    let a = TestServer::start("a", 204);
    let b = TestServer::start("b", 503);
    let proxy = Proxy::with_routes(&pool_config(&a, &b, "health /ready every 50ms"));
    proxy.wait_for_health(a.port, "healthy", 1);
    proxy.wait_for_health(b.port, "unhealthy", 1);
    let mut client = connect(proxy.port);
    assert_eq!(get(&mut client, "/").body, b"a");
    assert_eq!(get(&mut client, "/").body, b"a");
    b.health.store(200, Ordering::Relaxed);
    proxy.wait_for_health(b.port, "healthy", 1);
    assert_eq!(get(&mut client, "/").body, b"a");
    assert_eq!(get(&mut client, "/").body, b"b");
    a.health.store(500, Ordering::Relaxed);
    proxy.wait_for_health(a.port, "unhealthy", 1);
    assert_eq!(get(&mut client, "/").body, b"b");
    assert_eq!(get(&mut client, "/").body, b"b");
    b.health.store(302, Ordering::Relaxed);
    proxy.wait_for_health(b.port, "unhealthy", 2);
    assert!(get(&mut client, "/").first_line.contains(" 503 "));
    a.health.store(200, Ordering::Relaxed);
    proxy.wait_for_health(a.port, "healthy", 2);
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"a");
    // Finish pending probes before killing the proxy, which resets their sockets on Windows.
    drop((a, b));
}

#[test]
fn stalled_probe_times_out_and_only_affects_its_own_server() {
    let a = TestServer::start("a", 200);
    let b = TestServer::start("b", 200);
    let proxy = Proxy::with_routes(&pool_config(
        &a,
        &b,
        "health /ready every 100ms timeout 250ms",
    ));
    proxy.wait_for_health(a.port, "healthy", 1);
    proxy.wait_for_health(b.port, "healthy", 1);
    b.health.store(0, Ordering::Relaxed);
    proxy.wait_for_health(b.port, "unhealthy", 1);
    let mut client = connect(proxy.port);
    assert_eq!(get(&mut client, "/").body, b"a");
    assert_eq!(get(&mut client, "/").body, b"a");
    b.health.store(200, Ordering::Relaxed);
    proxy.wait_for_health(b.port, "healthy", 2);
    assert_eq!(get(&mut client, "/").body, b"a");
    assert_eq!(get(&mut client, "/").body, b"b");
    drop((a, b));
}

#[test]
fn forwards_body_headers_and_sequential_requests() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let (sender, receiver) = mpsc::channel();
    let backend_thread = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = backend.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let message = read_message(&mut BufReader::new(stream.try_clone().unwrap()));
            let body = message.body.clone();
            sender.send(message).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        }
    });

    let proxy = Proxy::start(backend_port, "");
    let mut client = connect(proxy.port);
    let payload = "hello world".repeat(8192);
    let post = format!(
        "POST /api/echo?x=1 HTTP/1.1\r\nHost: example.test\r\nContent-Length: {}\r\nX-Forwarded-For: 198.51.100.9\r\nX-Forwarded-Host: forged.test\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Port: 443\r\nX-Forwarded-Ssl: on\r\nForwarded: for=198.51.100.9\r\nX-Real-IP: 198.51.100.9\r\n\r\n{payload}",
        payload.len()
    );
    let first = send(&mut client, &post);
    assert!(first.first_line.contains(" 200 "));
    assert_eq!(first.body, payload.as_bytes());

    let second = send(
        &mut client,
        "GET /next HTTP/1.1\r\nHost: example.test\r\n\r\n",
    );
    assert!(second.first_line.contains(" 200 "));

    let first_upstream = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(first_upstream.first_line.starts_with("POST /api/echo?x=1 "));
    assert_eq!(first_upstream.body, payload.as_bytes());
    assert_eq!(
        first_upstream.headers["host"],
        format!("127.0.0.1:{backend_port}")
    );
    assert_eq!(first_upstream.headers["x-forwarded-for"], "127.0.0.1");
    assert_eq!(first_upstream.headers["x-forwarded-host"], "example.test");
    assert_eq!(first_upstream.headers["x-forwarded-proto"], "http");
    assert!(!first_upstream.headers.contains_key("x-forwarded-port"));
    assert!(!first_upstream.headers.contains_key("x-forwarded-ssl"));
    assert!(!first_upstream.headers.contains_key("forwarded"));
    assert!(!first_upstream.headers.contains_key("x-real-ip"));
    let second_upstream = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(second_upstream.first_line.starts_with("GET /next "));
    backend_thread.join().unwrap();

    let unmatched = send(
        &mut connect(proxy.port),
        "GET / HTTP/1.1\r\nHost: unknown.test\r\n\r\n",
    );
    assert!(unmatched.first_line.contains(" 404 "));
    let deadline = Instant::now() + Duration::from_secs(2);
    // Separate connections may be logged by different workers in either order.
    while proxy.stdout().matches("access method=").count() < 3 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let logs = proxy.stdout();
    for expected in [
        r#"method=POST host="example.test" path="/api/echo" status=200"#,
        r#"method=GET host="example.test" path="/next" status=200"#,
        r#"method=GET host="unknown.test" path="/" status=404 upstream=-"#,
    ] {
        assert_eq!(logs.matches(expected).count(), 1, "{logs}");
    }
}

#[test]
fn disconnected_upstream_returns_502() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let backend_thread = thread::spawn(move || {
        let (stream, _) = backend.accept().unwrap();
        drop(stream);
    });
    let proxy = Proxy::start(backend_port, "timeout connect 250ms\n");
    let response = send(
        &mut connect(proxy.port),
        "GET / HTTP/1.1\r\nHost: example.test\r\n\r\n",
    );
    assert!(
        response.first_line.contains(" 502 "),
        "got {:?}; stdout: {}; stderr: {}",
        response.first_line,
        proxy.stdout(),
        proxy.stderr()
    );
    backend_thread.join().unwrap();
}

#[test]
fn slow_upstream_returns_504() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let backend_thread = thread::spawn(move || {
        let (_stream, _) = backend.accept().unwrap();
        thread::sleep(Duration::from_millis(400));
    });
    let proxy = Proxy::start(backend_port, "timeout read 100ms\n");
    let response = send(
        &mut connect(proxy.port),
        "GET / HTTP/1.1\r\nHost: example.test\r\n\r\n",
    );
    assert!(response.first_line.contains(" 504 "), "{}", proxy.stderr());
    backend_thread.join().unwrap();
}

#[test]
fn timeout_after_response_starts_does_not_send_a_second_status() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let backend_thread = thread::spawn(move || {
        let (mut stream, _) = backend.accept().unwrap();
        let _request = read_message(&mut BufReader::new(stream.try_clone().unwrap()));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhi")
            .unwrap();
        thread::sleep(Duration::from_millis(400));
    });
    let proxy = Proxy::start(backend_port, "timeout read 100ms\n");
    let mut client = connect(proxy.port);
    client
        .get_mut()
        .write_all(b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n")
        .unwrap();
    let mut status = String::new();
    client.read_line(&mut status).unwrap();
    assert!(status.contains(" 200 "), "{status}");
    loop {
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
    }
    let mut body = Vec::new();
    client.read_to_end(&mut body).unwrap();
    assert_eq!(body, b"hi", "{}", proxy.stderr());
    backend_thread.join().unwrap();
}
