use super::{Proxy, TestServer, connect, get, read_headers, send};
use std::fs;
use std::io::Write;
use std::path::Path;

const ROOT: &str = "route example.test / -> static ./site";

fn site(dir: &Path) {
    let root = dir.join("site");
    fs::create_dir_all(root.join("guide")).unwrap();
    fs::create_dir(root.join("empty")).unwrap();
    fs::write(root.join("index.html"), b"home").unwrap();
    fs::write(root.join("guide/index.html"), b"guide").unwrap();
    fs::write(root.join("theme.css"), b"body {}").unwrap();
}

#[test]
fn index_assets_head_and_empty_files_share_a_connection() {
    let data: Vec<u8> = (0..=255).cycle().take(200_123).collect();
    let proxy = Proxy::with_files(ROOT, |dir| {
        site(dir);
        fs::write(dir.join("site/a file.unknownext"), &data).unwrap();
        fs::write(dir.join("site/empty.js"), []).unwrap();
    });
    let mut client = connect(proxy.port);
    let response = get(&mut client, "/?lang=en");
    assert_eq!(response.body, b"home");
    assert_eq!(response.headers["content-type"], "text/html");
    assert_eq!(response.headers["x-content-type-options"], "nosniff");
    assert_eq!(get(&mut client, "/guide/").body, b"guide");
    assert!(get(&mut client, "/empty/").first_line.contains(" 404 "));
    client
        .get_mut()
        .write_all(b"HEAD /theme.css HTTP/1.1\r\nHost: example.test\r\n\r\n")
        .unwrap();
    let (line, headers) = read_headers(&mut client);
    assert!(line.starts_with("HTTP/1.1 200 "));
    assert_eq!(headers["content-type"], "text/css");
    assert_eq!(headers["content-length"], "7");
    let empty = get(&mut client, "/empty.js");
    assert!(empty.first_line.starts_with("HTTP/1.1 200 "));
    assert_eq!(empty.headers["content-length"], "0");
    assert!(empty.headers["content-type"].contains("javascript"));
    let binary = get(&mut client, "/a%20file.unknownext?version=1");
    assert_eq!(binary.headers["content-type"], "application/octet-stream");
    assert_eq!(binary.body, data);
    assert!(get(&mut client, "/missing").first_line.contains(" 404 "));
}

#[test]
fn spa_is_opt_in_and_does_not_mask_api_routes_or_missing_assets() {
    let api = TestServer::start("backend", 200);
    let proxy = Proxy::with_files(
        &format!(
            "{ROOT} spa\nroute example.test /api -> http://127.0.0.1:{}",
            api.port
        ),
        |dir| {
            site(dir);
            fs::write(dir.join("site/api"), "shadow").unwrap();
        },
    );
    let mut client = connect(proxy.port);
    for path in ["/api", "/api/items"] {
        assert_eq!(get(&mut client, path).body, b"backend");
    }
    for path in ["/apix", "/orders/42", "/settings/"] {
        assert_eq!(get(&mut client, path).body, b"home");
    }
    assert_eq!(get(&mut client, "/theme.css").body, b"body {}");
    assert!(get(&mut client, "/missing.js").first_line.contains(" 404 "));
}

#[test]
fn directory_urls_preserve_relative_links_and_queries() {
    let proxy = Proxy::with_files("route * /docs -> static site spa", site);
    let mut client = connect(proxy.port);
    for (path, location, body) in [
        ("/docs?lang=en&v=1", "/docs/?lang=en&v=1", "home"),
        ("/docs/guide", "/docs/guide/", "guide"),
    ] {
        let response = get(&mut client, path);
        assert!(response.first_line.contains(" 308 "), "{path}");
        assert_eq!(response.headers["location"], location);
        assert!(response.body.is_empty());
        assert_eq!(get(&mut client, location).body, body.as_bytes());
    }
    // SPA routes are virtual paths. Only directories with an index redirect.
    assert_eq!(get(&mut client, "/docs/orders/42").body, b"home");
    assert!(get(&mut client, "/docs/empty").first_line.contains(" 404 "));
    assert!(
        get(&mut client, "/docs/theme.css/")
            .first_line
            .contains(" 404 ")
    );
}

#[test]
fn mount_strips_only_its_prefix_and_reloads_atomically() {
    let proxy = Proxy::with_files("route * /docs -> static site", site);
    let mut client = connect(proxy.port);
    assert_eq!(get(&mut client, "/docs/").body, b"home");
    assert_eq!(get(&mut client, "/docs/theme.css").body, b"body {}");
    for (directive, reason) in [
        ("route * /docs -> static missing", "static root"),
        ("route * /docs -> static site/theme.css", "static root"),
        ("route * /docs -> static site unknown", "static"),
        ("route * /docs -> static site/empty spa", "index.html"),
        ("route * /docs -> static", "directory"),
        (
            "route * /docs -> static site\nroute * /docs -> http://127.0.0.1:1",
            "duplicate route",
        ),
    ] {
        proxy.rewrite(0, directive);
        let err = proxy.control("check", false);
        assert!(err.contains("line ") && err.contains(reason), "{err}");
        proxy.control("reload", false);
        assert_eq!(get(&mut client, "/docs/").body, b"home");
    }
    proxy.rewrite(0, "route * /docs -> static site/guide");
    proxy.control("reload", true);
    assert_eq!(get(&mut client, "/docs/").body, b"guide");
    assert!(get(&mut client, "/docsx/").first_line.contains(" 404 "));
}

#[test]
fn static_is_still_a_valid_pool_name() {
    let api = TestServer::start("pool", 200);
    let proxy = Proxy::with_routes(&format!(
        "route * / -> static\npool static {{\nserver http://127.0.0.1:{}\n}}",
        api.port
    ));
    assert_eq!(get(&mut connect(proxy.port), "/").body, b"pool");
}

#[test]
fn rejects_unsafe_paths_even_with_spa_enabled() {
    let proxy = Proxy::with_files(&format!("{ROOT} spa"), |dir| {
        site(dir);
        fs::write(dir.join("site/.env"), "private").unwrap();
    });
    for path in [
        "/../plainroute.conf",
        "/%2E%2e/plainroute.conf",
        "/..%2fplainroute.conf",
        "/%2e%2e%5Cplainroute.conf",
        "/%00",
        "/%FF",
        "/invalid%xy",
        "/.env",
        "/%2Eenv",
        "/C%3A/windows",
        "//outside",
        "/a%2fb",
        "/%5Coutside",
    ] {
        let response = get(&mut connect(proxy.port), path);
        assert!(
            response.first_line.contains(" 404 "),
            "{path}: {}",
            response.first_line
        );
        assert!(response.body.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_escape_the_root_or_replace_an_index() {
    use std::os::unix::fs::symlink;
    let proxy = Proxy::with_files(ROOT, |dir| {
        site(dir);
        symlink("../plainroute.conf", dir.join("site/file")).unwrap();
        symlink("..", dir.join("site/outside")).unwrap();
        fs::create_dir(dir.join("site/link")).unwrap();
        symlink("../../plainroute.conf", dir.join("site/link/index.html")).unwrap();
    });
    for path in ["/file", "/outside/plainroute.conf", "/link/"] {
        let response = get(&mut connect(proxy.port), path);
        assert!(response.first_line.contains(" 404 "), "{path}");
        assert!(response.body.is_empty());
    }
}

#[test]
fn only_get_and_head_are_allowed_for_static_files() {
    let proxy = Proxy::with_files(ROOT, site);
    let request = "POST / HTTP/1.1\r\nHost: example.test\r\nContent-Length: 3\r\n\r\nfoo";
    let response = send(&mut connect(proxy.port), request);
    assert!(response.first_line.contains(" 405 "));
    assert_eq!(response.headers["allow"], "GET, HEAD");
    assert!(response.body.is_empty());
}
