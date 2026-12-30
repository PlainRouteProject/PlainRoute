//! Exercise two real foreground processes and retain ownership of both PIDs,
//! including on assertion failures.
use super::*;

struct Replacement(Child);

impl Replacement {
    fn launch(old: &Proxy) -> Self {
        let path = old.directory.path();
        Self(
            Command::new(env!("CARGO_BIN_EXE_plainroute"))
                .arg("upgrade")
                .arg(path.join("plainroute.conf"))
                .stdout(File::create(path.join("upgrade.out")).unwrap())
                .stderr(File::create(path.join("upgrade.err")).unwrap())
                .spawn()
                .unwrap(),
        )
    }

    fn wait(&mut self, success: bool, old: &Proxy) {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert_eq!(status.success(), success, "{status}: {}", Self::errors(old));
                return;
            }
            assert!(Instant::now() < until, "{}", Self::errors(old));
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn errors(old: &Proxy) -> String {
        fs::read_to_string(old.directory.path().join("upgrade.err")).unwrap()
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn upgrade_rejects_different_config_and_old_process_keeps_serving() {
    let a = TestServer::start("active", 200);
    let b = TestServer::start("changed", 200);
    let mut old = Proxy::start(a.port, "");
    old.rewrite(
        0,
        &format!("route example.test / -> http://127.0.0.1:{}", b.port),
    );
    Replacement::launch(&old).wait(false, &old);
    assert_eq!(get(&mut connect(old.port), "/").body, b"active");
    old.control("reload", true);
    assert_eq!(get(&mut connect(old.port), "/").body, b"changed");
    old.control("stop", true);
    old.wait_for_exit();
}

#[test]
fn upgrade_preserves_the_port_and_drains_an_in_flight_response() {
    let backend = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut old = Proxy::start(
        backend.local_addr().unwrap().port(),
        "health /live\ntimeout read 20s\n",
    );
    let mut client = connect(old.port);
    let mut upstream = begin_request(&backend, &mut client);
    let mut next = Replacement::launch(&old);
    let until = Instant::now() + Duration::from_secs(10);
    while !old.stderr().contains("shutdown started") {
        assert!(
            next.0.try_wait().unwrap().is_none() && Instant::now() < until,
            "{} {}",
            old.stderr(),
            Replacement::errors(&old)
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(old.child.try_wait().unwrap().is_none());
    assert!(
        get(&mut connect(old.port), "/live")
            .first_line
            .contains(" 200 ")
    );
    upstream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone")
        .unwrap();
    assert_eq!(read_message(&mut client).body, b"done");
    old.wait_for_exit();

    // After draining, only the replacement owns the control and TCP sockets.
    let server = TestServer::start("replacement", 200);
    old.rewrite(
        0,
        &format!("route example.test / -> http://127.0.0.1:{}", server.port),
    );
    old.control("reload", true);
    assert_eq!(get(&mut connect(old.port), "/").body, b"replacement");
    old.control("stop", true);
    next.wait(true, &old);
    old.control("stop", false);
}

#[test]
fn upgrade_inherits_the_management_listener() {
    let backend = TestServer::start("ok", 200);
    let key = "test-key-handoff-1234567890123456789";
    let config = format!(
        "admin 127.0.0.1:0 token_file admin.key\nroute example.test / -> http://127.0.0.1:{}\n",
        backend.port
    );
    let mut old = Proxy::with_files(&config, |dir| {
        fs::write(dir.join("admin.key"), key).unwrap()
    });
    let admin: u16 = old
        .stdout()
        .lines()
        .find_map(|s| s.strip_prefix("plainroute admin listening on 127.0.0.1:"))
        .unwrap()
        .parse()
        .unwrap();
    let mut next = Replacement::launch(&old);
    old.wait_for_exit();
    let response = send(
        &mut connect(admin),
        &format!(
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{admin}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(response.first_line.contains(" 200 "));
    assert_eq!(get(&mut connect(old.port), "/").body, b"ok");
    old.control("stop", true);
    next.wait(true, &old);
}

#[test]
fn upgrade_preserves_https_with_a_valid_certificate() {
    let backend = TestServer::start("secure", 200);
    let identity = tls::identity();
    let mut old = tls::start(&backend, &identity);
    assert_eq!(
        get(&mut tls::https(old.port, &identity), "/").body,
        b"secure"
    );
    let mut next = Replacement::launch(&old);
    old.wait_for_exit();
    assert_eq!(
        get(&mut tls::https(old.port, &identity), "/").body,
        b"secure"
    );
    old.control("stop", true);
    next.wait(true, &old);
}
