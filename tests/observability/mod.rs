use super::*;
fn status(res: &Message, code: u16) {
    assert!(
        res.first_line.contains(&format!(" {code} ")),
        "{}",
        res.first_line
    );
}
#[test]
fn route_index_preserves_longest_prefix_and_host_isolation() {
    let conf = "route * / -> static fallback\nroute legacy.test /api -> static api\nsite example.test alias.test {\n route /app -> static app\n route /app/long -> static long\n}";
    let proxy = Proxy::with_files(conf, |dir| {
        for (folder, path) in [
            ("fallback", "other"),
            ("api", "path"),
            ("app", "path"),
            ("long", "path"),
        ] {
            fs::create_dir(dir.join(folder)).unwrap();
            fs::write(dir.join(folder).join(path), folder).unwrap();
        }
    });
    let mut client = connect(proxy.port);
    for (host, path, expected) in [
        ("legacy.test", "/other", "fallback"),
        ("LeGaCy.test:82", "/api/path", "api"),
        ("EXAMPLE.TEST", "/app/path", "app"),
        ("alias.test", "/app/long/path", "long"),
    ] {
        assert_eq!(
            send(
                &mut client,
                &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")
            )
            .body,
            expected.as_bytes()
        );
    }
    status(&get(&mut client, "/other"), 404);
}
