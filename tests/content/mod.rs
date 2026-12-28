use super::{Message, Proxy, connect, read_headers, read_message};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

const SETTINGS: &str = "compress brotli gzip\ncache 60s\n";

fn fetch(proxy: &Proxy, method: &str, path: &str, headers: &str) -> Message {
    let mut client = connect(proxy.port);
    write!(
        client.get_mut(),
        "{method} {path} HTTP/1.1\r\nHost: example.test\r\n{headers}\r\n"
    )
    .unwrap();
    let (first_line, headers) = read_headers(&mut client);
    assert!(first_line.contains(" 200 "), "{path}: {first_line}");
    let mut body = Vec::new();
    if method != "HEAD" {
        if let Some(size) = headers.get("content-length") {
            body.resize(size.parse().unwrap(), 0);
            client.read_exact(&mut body).unwrap();
        } else {
            assert_eq!(headers["transfer-encoding"], "chunked");
            loop {
                let mut line = String::new();
                client.read_line(&mut line).unwrap();
                let size = usize::from_str_radix(line.trim(), 16).unwrap();
                let offset = body.len();
                body.resize(offset + size, 0);
                client.read_exact(&mut body[offset..]).unwrap();
                let mut crlf = [0; 2];
                client.read_exact(&mut crlf).unwrap();
                assert_eq!(&crlf, b"\r\n");
                if size == 0 {
                    break;
                }
            }
        }
    }
    Message {
        first_line,
        headers,
        body,
    }
}

fn decoded(response: &Message) -> Vec<u8> {
    let mut bytes = Vec::new();
    match response.headers.get("content-encoding").map(String::as_str) {
        Some("br") => brotli::Decompressor::new(response.body.as_slice(), 4096)
            .read_to_end(&mut bytes)
            .unwrap(),
        Some("gzip") => flate2::read::GzDecoder::new(response.body.as_slice())
            .read_to_end(&mut bytes)
            .unwrap(),
        None => return response.body.clone(),
        other => panic!("unexpected coding {other:?}"),
    };
    bytes
}

#[test]
fn compression_negotiates_and_cached_files_follow_edits() {
    let data = "hello Plainroute!\n".repeat(9000);
    let proxy = Proxy::with_files(&format!("{SETTINGS}route * / -> static site"), |dir| {
        fs::create_dir(dir.join("site")).unwrap();
        fs::write(dir.join("site/index.html"), &data).unwrap();
    });
    for (offers, expected) in [
        ("gzip;q=1, br;q=0.25", Some("gzip")),
        ("gzip, br", Some("br")),
        ("gzip;q=0, br;q=0", None),
        ("br;q=0, *;q=1", Some("gzip")),
    ] {
        let header = format!("Accept-Encoding: {offers}\r\n");
        let first = fetch(&proxy, "GET", "/", &header);
        assert_eq!(
            first.headers.get("content-encoding").map(String::as_str),
            expected
        );
        assert_eq!(first.headers["vary"], "Accept-Encoding");
        assert_eq!(decoded(&first), data.as_bytes());
        let next = fetch(&proxy, "GET", "/", &header);
        assert!(next.headers["age"].parse::<u64>().is_ok());
        assert_eq!(decoded(&next), data.as_bytes());
    }
    let head = fetch(&proxy, "HEAD", "/", "Accept-Encoding: gzip\r\n");
    assert_eq!(head.headers["content-encoding"], "gzip");
    assert!(head.body.is_empty());
    fs::write(proxy.directory.path().join("site/index.html"), "updated").unwrap();
    assert_eq!(
        fetch(&proxy, "GET", "/", "Accept-Encoding: gzip, br\r\n").body,
        b"updated"
    );
}

#[test]
fn cached_directory_tracks_which_index_was_selected() {
    let proxy = Proxy::with_files(
        "cache 60s\nroute * / -> static pages index first.html next.htm",
        |dir| {
            fs::create_dir(dir.join("pages")).unwrap();
            fs::write(dir.join("pages/next.htm"), "next").unwrap();
        },
    );
    let pages = proxy.directory.path().join("pages");
    let stamp = fs::metadata(pages.join("next.htm"))
        .unwrap()
        .modified()
        .unwrap();
    let get = || fetch(&proxy, "GET", "/", "");
    assert_eq!(get().body, b"next");
    assert!(get().headers.contains_key("age"));
    let mut first = fs::File::create(pages.join("first.html")).unwrap();
    first.write_all(b"main").unwrap();
    first.set_modified(stamp).unwrap();
    drop(first);
    assert_eq!(get().body, b"main");
    assert!(get().headers.contains_key("age"));
    fs::remove_file(pages.join("first.html")).unwrap();
    assert_eq!(get().body, b"next");
}

// A counter in each response identifies the precise origin request, even
// when different cached variants are served over separate worker connections.
struct Origin {
    port: u16,
    done: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Origin {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let worker = thread::spawn(move || {
            for (counter, stream) in listener.incoming().enumerate() {
                let mut stream = stream.unwrap();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let request = read_message(&mut BufReader::new(&mut stream));
                let path = request.first_line.split_whitespace().nth(1).unwrap();
                let controls = match path {
                    "/cookie" => "Cache-Control: max-age=60\r\nSet-Cookie: id=abc",
                    "/private" => "Cache-Control: private, max-age=60",
                    "/forbid" => "Cache-Control: no-store",
                    "/check" => "Cache-Control: no-cache, max-age=60",
                    "/expired" => "Cache-Control: s-maxage=5, max-age=60\r\nAge: 5",
                    "/vary" => "Cache-Control: public, max-age=60\r\nVary: X-Token",
                    "/all" => "Cache-Control: max-age=60\r\nVary: *",
                    "/raw" => "Cache-Control: max-age=60, no-transform",
                    "/unmarked" => "X-Upstream: unmarked",
                    _ => "Cache-Control: public, max-age=60\r\nVary: Accept-Language",
                };
                let lang = request
                    .headers
                    .get("accept-language")
                    .map_or("en", String::as_str);
                let mime = match path {
                    "/grpc" => "application/grpc+proto",
                    "/events" => "text/event-stream; charset=utf-8",
                    _ => "text/plain",
                };
                let body = if path == "/port" {
                    request.headers["x-forwarded-port"].clone()
                } else {
                    format!("{counter}-{lang}-{}", "x".repeat(2500))
                };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n{controls}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        Self {
            port,
            done,
            worker: Some(worker),
        }
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn proxy_variants_are_separate_and_writes_invalidate() {
    let origin = Origin::start();
    let proxy = Proxy::start(origin.port, SETTINGS);
    let gzip = "Accept-Encoding: gzip\r\n";
    let first = fetch(&proxy, "GET", "/data", gzip);
    assert_eq!(first.headers["content-encoding"], "gzip");
    assert_eq!(
        decoded(&first),
        decoded(&fetch(&proxy, "GET", "/data", gzip))
    );
    let identity = fetch(&proxy, "GET", "/data", "");
    assert!(!identity.headers.contains_key("content-encoding"));
    assert_ne!(identity.body, decoded(&first));
    let fr = fetch(&proxy, "GET", "/data", "Accept-Language: fr\r\n");
    assert_ne!(fr.body, identity.body);
    assert_eq!(fetch(&proxy, "GET", "/data", "").body, identity.body);
    assert_ne!(fetch(&proxy, "GET", "/data?v=2", "").body, identity.body);
    fetch(&proxy, "POST", "/data", "Content-Length: 0\r\n");
    assert_ne!(fetch(&proxy, "GET", "/data", "").body, identity.body);
    assert_ne!(
        decoded(&fetch(&proxy, "GET", "/data", gzip)),
        decoded(&first)
    );
    let raw = fetch(&proxy, "GET", "/raw", gzip);
    assert!(!raw.headers.contains_key("content-encoding"));
}

#[test]
fn cache_only_requests_do_not_reach_the_origin_on_a_miss() {
    let origin = Origin::start();
    let proxy = Proxy::start(origin.port, "cache 60s\n");
    let mut client = connect(proxy.port);
    write!(
        client.get_mut(),
        "GET /data HTTP/1.1\r\nHost: example.test\r\nCache-Control: only-if-cached\r\n\r\n"
    )
    .unwrap();
    let (line, _) = read_headers(&mut client);
    assert!(line.contains(" 504 "), "{line}");
    let first = fetch(&proxy, "GET", "/data", "");
    assert!(first.body.starts_with(b"0-en-"));
    let hit = fetch(&proxy, "GET", "/data", "Cache-Control: only-if-cached\r\n");
    assert_eq!(hit.body, first.body);
}

#[test]
fn proxy_bypasses_sensitive_or_nonreusable_responses() {
    let origin = Origin::start();
    let proxy = Proxy::start(origin.port, SETTINGS);
    for path in [
        "/cookie",
        "/private",
        "/forbid",
        "/check",
        "/expired",
        "/vary",
        "/all",
        "/unmarked",
    ] {
        assert_ne!(
            fetch(&proxy, "GET", path, "").body,
            fetch(&proxy, "GET", path, "").body,
            "{path}"
        );
    }
    let cached = fetch(&proxy, "GET", "/public", "").body;
    for path in ["/grpc", "/events"] {
        let header = "Accept-Encoding: br, gzip\r\n";
        let response = fetch(&proxy, "GET", path, header);
        assert!(!response.headers.contains_key("content-encoding"));
        assert_ne!(response.body, fetch(&proxy, "GET", path, header).body);
    }
    for header in [
        "Cookie: id=9",
        "Authorization: Bearer abc",
        "Cache-Control: no-store",
        "Range: bytes=0-8",
        "Cache-Control: no-cache",
    ] {
        let header = format!("{header}\r\n");
        let a = fetch(&proxy, "GET", "/public", &header);
        let b = fetch(&proxy, "GET", "/public", &header);
        assert_ne!(a.body, cached, "{header}");
        assert_ne!(a.body, b.body, "{header}");
    }
    assert_ne!(fetch(&proxy, "GET", "/public", "").body, cached);
}

#[test]
fn defaults_pass_through_and_malformed_settings_are_rejected() {
    let origin = Origin::start();
    let proxy = Proxy::start(origin.port, "");
    let a = fetch(&proxy, "GET", "/", "Accept-Encoding: gzip\r\n");
    let b = fetch(&proxy, "GET", "/", "Accept-Encoding: gzip\r\n");
    assert_ne!(a.body, b.body);
    assert!(!a.headers.contains_key("content-encoding"));
    for line in [
        "compress",
        "compress zstd",
        "compress gzip gzip",
        "compress gzip\ncompress brotli",
        "cache 0s",
        "cache forever",
        "cache 2s\ncache 1s",
    ] {
        proxy.rewrite(
            0,
            &format!("{line}\nroute * / -> http://127.0.0.1:{}", origin.port),
        );
        let err = proxy.control("check", false);
        assert!(
            err.contains("line ") && (err.contains("compress") || err.contains("cache")),
            "{err}"
        );
    }
}

#[test]
fn edited_requests_keep_compression_and_skip_shared_proxy_cache() {
    let origin = Origin::start();
    let proxy = Proxy::with_routes(&format!(
        "{SETTINGS}site example.test {{
        proxy http://127.0.0.1:{}
        request_header Accept-Language fa
        response_header X-Site app
    }}",
        origin.port
    ));
    let gzip = "Accept-Encoding: gzip\r\n";
    for i in 0..2 {
        let response = fetch(&proxy, "GET", "/data", gzip);
        assert_eq!(response.headers["x-site"], "app");
        assert_eq!(response.headers["content-encoding"], "gzip");
        assert!(decoded(&response).starts_with(format!("{i}-fa-").as_bytes()));
    }
    let offline = super::send(
        &mut connect(proxy.port),
        "GET /data HTTP/1.1\r\nHost: example.test\r\nCache-Control: only-if-cached\r\n\r\n",
    );
    assert!(offline.first_line.contains(" 504 "));
    assert_eq!(offline.headers["x-site"], "app");
}

#[test]
fn cached_responses_are_scoped_to_the_forwarded_port() {
    let origin = Origin::start();
    let proxy = Proxy::with_routes(&format!(
        "listen 127.0.0.2:0 http\ncache 60s\nsite example.test {{\nproxy http://127.0.0.1:{}\n}}",
        origin.port
    ));
    let other = proxy
        .stdout()
        .lines()
        .nth(1)
        .unwrap()
        .strip_prefix("plainroute listening on ")
        .unwrap()
        .to_string();
    let first = fetch(&proxy, "GET", "/port", "");
    assert!(
        fetch(&proxy, "GET", "/port", "")
            .headers
            .contains_key("age")
    );
    let mut client = BufReader::new(TcpStream::connect(&other).unwrap());
    client
        .get_mut()
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let second = super::get(&mut client, "/port");
    assert!(second.first_line.contains(" 200 "));
    let actual_port = other.parse::<std::net::SocketAddr>().unwrap().port();
    assert_eq!(first.body, proxy.port.to_string().as_bytes());
    assert_eq!(second.body, actual_port.to_string().as_bytes());
}

#[test]
fn site_headers_apply_content_policy_before_encoding_and_cache_lookup() {
    let origin = Origin::start();
    let proxy = Proxy::with_files(
        &format!(
            "{SETTINGS}site example.test {{
        proxy http://127.0.0.1:{}
        route /docs -> static pages
        response_header Cache-Control no-store, no-transform
    }}",
            origin.port
        ),
        |dir| {
            fs::create_dir(dir.join("pages")).unwrap();
            fs::write(dir.join("pages/index.html"), "data".repeat(300)).unwrap();
        },
    );
    for path in ["/data", "/docs/"] {
        for _ in 0..2 {
            let response = fetch(&proxy, "GET", path, "Accept-Encoding: gzip\r\n");
            assert_eq!(response.headers["cache-control"], "no-store, no-transform");
            assert!(!response.headers.contains_key("content-encoding"));
            assert!(!response.headers.contains_key("age"));
        }
    }
}
