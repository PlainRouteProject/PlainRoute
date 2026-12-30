use super::*;
#[test]
fn shared_settings_include_environment_and_reload() {
    let a = TestServer::start("first", 200);
    let b = TestServer::start("second", 200);
    let route = |port| {
        format!(
            "site example.test {{\nuse common\nproxy http://127.0.0.1:${{PLAINROUTE_TEST_NO_PORT_03:-{port}}}\n}}\n"
        )
    };
    let proxy = Proxy::with_files("reload auto\ninclude sites/*.conf\n", |dir| {
        fs::create_dir(dir.join("sites")).unwrap();
        fs::write(dir.join("sites/app.conf"), "include nested.inc\n").unwrap();
        fs::write(dir.join("sites/nested.inc"), route(a.port)).unwrap();
        fs::write(
            dir.join("sites/common.conf"),
            "snippet common {\nresponse_header X-Origin checked\n}",
        )
        .unwrap();
    });
    let mut client = connect(proxy.port);
    let first = get(&mut client, "/");
    assert_eq!(first.body, b"first");
    assert_eq!(first.headers["x-origin"], "checked");
    let dir = proxy.directory.path().join("sites");
    let include = dir.join("nested.inc");
    fs::write(&include, "site example.test {\nwrong\n}").unwrap();
    let err = proxy.control("reload", false);
    assert!(
        err.contains("nested.inc") && err.contains("line 2"),
        "{err}"
    );
    assert_eq!(get(&mut client, "/").body, b"first");
    fs::write(&include, route(b.port)).unwrap();
    let until = Instant::now() + Duration::from_secs(8);
    while get(&mut client, "/").body != b"second" {
        assert!(Instant::now() < until, "{}", proxy.stderr());
        thread::sleep(Duration::from_millis(50));
    }
    fs::write(
        dir.join("extra.conf"),
        "route foo.test / -> http://127.0.0.1:1",
    )
    .unwrap();
    let foo = "GET / HTTP/1.1\r\nHost: foo.test\r\n\r\n";
    for exists in [true, false] {
        if !exists {
            fs::remove_file(dir.join("extra.conf")).unwrap();
        }
        let until = Instant::now() + Duration::from_secs(8);
        while send(&mut connect(proxy.port), foo)
            .first_line
            .contains(" 404 ")
            == exists
        {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn unsafe_interpolation_and_inclusion_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("proxy.conf");
    for (line, expected) in [
        ("include proxy.conf", "cycle"),
        ("include missing*.conf", "matched no files"),
        (
            "snippet x {\nuse y\n}\nsnippet y {\nuse x\n}\nuse x",
            "cycle",
        ),
        (
            "snippet x {\nlimit body 4M\n}\nsnippet x {\nlimit body 4M\n}",
            "duplicate",
        ),
        ("use unknown", "unknown snippet"),
        ("route * / -> ${MISSING_REQUIRED}", "MISSING_REQUIRED"),
        ("route * / -> ${TEST_BAD}", "invalid"),
    ] {
        fs::write(&file, line).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_plainroute"))
            .arg("check")
            .arg(&file)
            .env_remove("MISSING_REQUIRED")
            .env("TEST_BAD", "leaked-secret\nsite nope {")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(expected), "{err}");
        assert!(!err.contains("leaked-secret"));
    }
    for line in [
        "route * / -> ${TOKEN}",
        "include ${TOKEN}",
        "${TOKEN} proxy.conf",
    ] {
        fs::write(&file, format!("{line}\nlisten 127.0.0.1:0\n")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_plainroute"))
            .arg("check")
            .arg(&file)
            .env("TOKEN", "privatepoolname")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains("line 1") && !err.contains("privatepoolname"),
            "{err}"
        );
    }
    fs::write(
        &file,
        "listen 127.0.0.1:0\nroute * / -> http://127.0.0.1:${PORT}",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_plainroute"))
        .arg("check")
        .arg(&file)
        .env("PORT", "8001")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}
