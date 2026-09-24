use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

struct Proxy {
    child: Child,
    directory: PathBuf,
}

impl Proxy {
    fn start(listen_port: u16, upstream_port: u16, directives: &str) -> Self {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("plainroute-test-{}-{id}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let config = directory.join("plainroute.conf");
        fs::write(
            &config,
            format!(
                "listen 127.0.0.1:{listen_port}\n{directives}route example.test / -> http://127.0.0.1:{upstream_port}\n"
            ),
        )
        .unwrap();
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
        let mut proxy = Self { child, directory };
        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", listen_port)).is_err() {
            if proxy.child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                panic!("Plainroute did not start: {}", proxy.stderr());
            }
            thread::sleep(Duration::from_millis(25));
        }
        proxy
    }

    fn stdout(&self) -> String {
        fs::read_to_string(self.directory.join("stdout.log")).unwrap()
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.directory.join("stderr.log")).unwrap()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for name in ["plainroute.conf", "stdout.log", "stderr.log"] {
            let _ = fs::remove_file(self.directory.join(name));
        }
        let _ = fs::remove_dir(&self.directory);
    }
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Message {
    first_line: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_message(reader: &mut BufReader<TcpStream>) -> Message {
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

fn send(reader: &mut BufReader<TcpStream>, request: &str) -> Message {
    reader.get_mut().write_all(request.as_bytes()).unwrap();
    read_message(reader)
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

    let port = free_port();
    let proxy = Proxy::start(port, backend_port, "");
    let mut client = connect(port);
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
        &mut connect(port),
        "GET / HTTP/1.1\r\nHost: unknown.test\r\n\r\n",
    );
    assert!(unmatched.first_line.contains(" 404 "));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !proxy.stdout().contains("status=404") && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let logs = proxy.stdout();
    assert!(logs.contains("method=POST"), "{logs}");
    assert!(logs.contains("status=200"), "{logs}");
    assert!(logs.contains("status=404"), "{logs}");
}

#[test]
fn disconnected_upstream_returns_502() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let backend_thread = thread::spawn(move || {
        let (stream, _) = backend.accept().unwrap();
        drop(stream);
    });
    let port = free_port();
    let proxy = Proxy::start(port, backend_port, "timeout connect 250ms\n");
    let response = send(
        &mut connect(port),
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
    let port = free_port();
    let proxy = Proxy::start(port, backend_port, "timeout read 100ms\n");
    let response = send(
        &mut connect(port),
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
    let port = free_port();
    let proxy = Proxy::start(port, backend_port, "timeout read 100ms\n");
    let mut client = connect(port);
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
