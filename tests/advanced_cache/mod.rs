use super::*;

struct Origin {
    port: u16,
    status: Arc<AtomicU16>,
}

impl Origin {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let status = Arc::new(AtomicU16::new(200));
        let code = status.clone();
        thread::spawn(move || {
            for (counter, incoming) in listener.incoming().enumerate() {
                let mut stream = incoming.unwrap();
                let status = code.load(Ordering::Acquire);
                if status == 0 {
                    break;
                }
                let req = read_message(&mut BufReader::new(&mut stream));
                let cc = if req.first_line.starts_with("GET /strict ") {
                    "max-age=120, must-revalidate"
                } else if req.first_line.starts_with("GET /secret ") {
                    "private"
                } else {
                    "public, max-age=120"
                };
                let body = format!("v{counter}");
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\nCache-Control: {cc}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { port, status }
    }
}
impl Drop for Origin {
    fn drop(&mut self) {
        self.status.store(0, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn read(p: &Proxy, path: &str, headers: &str) -> Message {
    send(
        &mut connect(p.port),
        &format!("GET {path} HTTP/1.1\r\nHost: example.test\r\n{headers}\r\n"),
    )
}

#[test]
fn disk_survives_reload_isolates_changed_routes_and_purges() {
    let origin = Origin::new();
    let key = "plainroute-test-cache-admin-1234567890";
    let config = format!(
        "cache_disk data 4MiB\ncache 5m\nadmin 127.0.0.1:0 token_file admin.key\nroute example.test / -> http://127.0.0.1:{}\n",
        origin.port
    );
    let p = Proxy::with_files(&config, |dir| {
        fs::write(dir.join("admin.key"), key).unwrap()
    });
    let admin: u16 = p
        .stdout()
        .lines()
        .find_map(|s| s.strip_prefix("plainroute admin listening on 127.0.0.1:"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(read(&p, "/", "").body, b"v0");
    assert_eq!(read(&p, "/", "").body, b"v0");
    p.control("reload", true);
    assert_eq!(read(&p, "/", "").body, b"v0");
    let purge = |token: &str| {
        send(
            &mut connect(admin),
            &format!(
                "POST /api/cache/purge HTTP/1.1\r\nHost: 127.0.0.1:{admin}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
    };
    assert!(!purge("invalid").first_line.contains(" 200 "));
    assert_eq!(read(&p, "/", "").body, b"v0");
    assert!(purge(key).first_line.contains(" 200 "));
    assert_eq!(read(&p, "/", "").body, b"v1");
    assert_eq!(read(&p, "/", "Cookie: user=a\r\n").body, b"v2");
    assert_eq!(read(&p, "/secret", "").body, b"v3");
    assert_eq!(read(&p, "/secret", "").body, b"v4");
    let other = Origin::new();
    p.rewrite(
        0,
        &config.replace(
            &format!("http://127.0.0.1:{}", origin.port),
            &format!("http://127.0.0.1:{}", other.port),
        ),
    );
    p.control("reload", true);
    assert_eq!(read(&p, "/", "").body, b"v0");
}

#[test]
fn stale_requires_matching_variant_and_backend_failure() {
    for disk in ["", "cache_disk db 2MiB\n"] {
        let origin = Origin::new();
        let p = Proxy::start(origin.port, &format!("cache 80ms\ncache_stale 5s\n{disk}"));
        assert_eq!(read(&p, "/", "").body, b"v0");
        assert_eq!(read(&p, "/strict", "").body, b"v1");
        thread::sleep(Duration::from_millis(130));
        origin.status.store(503, Ordering::Release);
        let hit = read(&p, "/", "");
        assert!(
            hit.first_line.contains(" 200 "),
            "{} {}",
            hit.first_line,
            p.stderr()
        );
        assert_eq!(hit.body, b"v0");
        assert_eq!(hit.headers["x-plainroute-cache"], "stale");
        for (path, headers) in [
            ("/strict", ""),
            ("/", "Accept-Language: it\r\n"),
            ("/", "Authorization: Bearer test\r\n"),
        ] {
            assert!(read(&p, path, headers).first_line.contains(" 503 "));
        }
        drop(origin);
        assert_eq!(read(&p, "/", "").body, b"v0");
    }
}

#[test]
fn invalid_cache_settings_fail_closed() {
    let origin = Origin::new();
    let p = Proxy::start(origin.port, "");
    for bad in [
        "cache_disk data 2MiB",
        "cache_stale 5s",
        "cache 1m\ncache_disk data 0",
        "cache 5m\ncache_disk data -1",
        "cache 10s\ncache_stale 0s",
        "cache 1h\ncache_stale 5s\ncache_stale 6s",
    ] {
        p.rewrite(
            0,
            &format!("{bad}\nroute * / -> http://127.0.0.1:{}", origin.port),
        );
        assert!(p.control("check", false).contains("cache"));
    }
}

#[test]
fn a_new_404_retires_stale_fallback() {
    let origin = Origin::new();
    let proxy = Proxy::start(
        origin.port,
        "cache 100ms\ncache_stale 10s\ncache_disk data 4MiB\n",
    );
    assert_eq!(read(&proxy, "/", "").body, b"v0");
    thread::sleep(Duration::from_millis(150));
    origin.status.store(404, Ordering::Release);
    assert!(read(&proxy, "/", "").first_line.contains(" 404 "));
    origin.status.store(500, Ordering::Release);
    assert!(read(&proxy, "/", "").first_line.contains(" 500 "));
}

#[test]
fn route_ttl_can_enable_or_disable_caching_and_isolates_header_matches() {
    for global in ["", "cache 30s\n"] {
        let origin = Origin::new();
        let p = Proxy::with_routes(&format!(
            r"{global}cache_disk data 4MiB
site example.test {{
    route /api {{
        header X-Tier gold
        cache 1m
        proxy http://127.0.0.1:{0}
    }}
    route /api -> http://127.0.0.1:{0}
    route /live {{
        cache off
        proxy http://127.0.0.1:{0}
    }}
}}",
            origin.port
        ));
        assert_eq!(read(&p, "/api", "X-Tier: gold\r\n").body, b"v0");
        assert_eq!(read(&p, "/api", "").body, b"v1");
        assert_eq!(read(&p, "/api", "X-Tier: gold\r\n").body, b"v0");
        let expected = if global.is_empty() { b"v2" } else { b"v1" };
        assert_eq!(read(&p, "/api", "").body, expected);
        let first = read(&p, "/live", "").body;
        assert_ne!(read(&p, "/live", "").body, first);
    }
}
