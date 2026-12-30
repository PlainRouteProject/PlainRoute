use super::*;
const CONFIG: &str =
    "admin 127.0.0.1:0 token_file admin.key\nroute example.test / -> http://127.0.0.1:1\n";
const KEY: &str = "admin-test-token-1234567890123456789";
fn admin_port(proxy: &Proxy) -> u16 {
    proxy
        .stdout()
        .lines()
        .find_map(|s| s.strip_prefix("plainroute admin listening on 127.0.0.1:"))
        .unwrap()
        .parse()
        .unwrap()
}
fn api(port: u16, method: &str, path: &str, key: &str, extra: &str) -> Message {
    send(
        &mut connect(port),
        &format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {key}\r\n{extra}Connection: close\r\nContent-Length: 0\r\n\r\n"
        ),
    )
}
#[test]
fn dedicated_admin_checks_identity_rotation_and_generation() {
    let p = Proxy::with_files(CONFIG, |dir| {
        fs::write(dir.join("admin.key"), format!("{KEY}\n")).unwrap()
    });
    let port = admin_port(&p);
    for (path, expected) in [
        ("/", "Plainroute"),
        ("/panel.js", "/api/status"),
        ("/panel.css", "body"),
    ] {
        let response = api(port, "GET", path, "", "");
        assert!(response.first_line.contains(" 200 "));
        assert!(String::from_utf8_lossy(&response.body).contains(expected));
    }
    let status = |key| api(port, "GET", "/api/status", key, "");
    let reload = |key| api(port, "POST", "/api/reload", key, "");
    assert!(status("bad").first_line.contains(" 401 "));
    assert!(reload("bad").first_line.contains(" 401 "));
    assert!(
        api(
            port,
            "GET",
            "/api/status",
            KEY,
            "Authorization: Bearer other\r\n"
        )
        .first_line
        .contains(" 401 ")
    );
    assert!(
        api(
            port,
            "POST",
            "/api/reload",
            KEY,
            "Origin: http://example.test\r\n"
        )
        .first_line
        .contains(" 403 ")
    );
    assert!(
        api(port, "GET", "/api/reload", KEY, "")
            .first_line
            .contains(" 405 ")
    );
    assert!(
        !api(p.port, "GET", "/api/status", KEY, "")
            .first_line
            .contains(" 200 ")
    );
    let read_status = |key| serde_json::from_slice::<serde_json::Value>(&status(key).body).unwrap();
    assert_eq!(read_status(KEY)["generation"], 1);
    p.rewrite(0, "bad directive");
    assert!(reload(KEY).first_line.contains(" 409 "));
    assert_eq!(read_status(KEY)["generation"], 1);
    p.rewrite(0, &CONFIG.replace("127.0.0.1:0", "0.0.0.0:0"));
    assert!(reload(KEY).first_line.contains(" 409 "));
    p.rewrite(0, CONFIG);
    let next = "next-admin-key-12345678901234567890";
    fs::write(p.directory.path().join("admin.key"), next).unwrap();
    assert!(reload(KEY).first_line.contains(" 200 "));
    assert!(status(KEY).first_line.contains(" 401 "));
    let result = read_status(next);
    assert_eq!(result["generation"], 2);
    assert_eq!(result["routes"], 1);
    assert!(result["requests"].as_u64().unwrap() >= 1);
    assert!(!result.to_string().contains(next));
}

#[test]
fn admin_requires_a_strong_token_and_a_separate_loopback_port() {
    let p = Proxy::with_files(CONFIG, |dir| fs::write(dir.join("admin.key"), KEY).unwrap());
    for admin in ["0.0.0.0:9090", "[::]:9090", "127.0.0.1:8080"] {
        p.rewrite(8080, &CONFIG.replace("127.0.0.1:0", admin));
        p.control("check", false);
    }
    p.rewrite(
        0,
        &format!(
            "{}tcp 9090 {{\n proxy 127.0.0.1:3000\n}}\n",
            CONFIG.replace("127.0.0.1:0", "127.0.0.1:9090")
        ),
    );
    assert!(p.control("check", false).contains("conflicts"));
    p.rewrite(0, CONFIG);
    fs::write(p.directory.path().join("admin.key"), "short").unwrap();
    assert!(p.control("check", false).contains("32"));
    assert!(
        api(admin_port(&p), "GET", "/api/status", KEY, "")
            .first_line
            .contains(" 200 ")
    );
}
