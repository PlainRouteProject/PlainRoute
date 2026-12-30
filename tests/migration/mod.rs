use super::*;
use std::path::Path;

fn convert(path: &Path, mode: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_plainroute"))
        .args(["migrate", "nginx"])
        .arg(path)
        .args(mode)
        .output()
        .unwrap()
}

#[test]
fn convert_nginx_http_sites_pools_and_headers_then_plainroute_check() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("nginx.conf");
    fs::write(
        &src,
        r#"
        http {
            upstream service { least_conn; server 127.0.0.1:3000 weight=2; server 127.0.0.1:3001; }
            include sites/*.conf;
        }"#,
    )
    .unwrap();
    fs::create_dir(dir.path().join("sites")).unwrap();
    fs::write(
        dir.path().join("sites/one.conf"),
        r#"
        server {
            listen 8080;
            server_name api.test www.api.test;
            client_max_body_size 32m;
            location / {
                proxy_set_header X-Forwarded-Host $host;
                proxy_set_header Host $host;
                proxy_set_header X-Forwarded-Port $server_port;
                proxy_connect_timeout 3;
                proxy_pass http://service;
            }
        }
        server { listen 8080; server_name docs.test; root public; index index.html index.htm; }
    "#,
    )
    .unwrap();
    fs::create_dir(dir.path().join("public")).unwrap();
    let report = convert(&src, &["--check"]);
    assert!(
        report.status.success() && report.stdout.is_empty(),
        "{report:?}"
    );
    let out = convert(&src, &[]);
    let s = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    for part in [
        "site api.test www.api.test {",
        "limit body 32MiB",
        "timeout connect 3s",
        "preserve_host name",
        "proxy service",
        "balance least_connections",
        "weight 2",
        "static public index index.html index.htm",
    ] {
        assert!(s.contains(part), "{part} missing: {s}");
    }
    fs::write(dir.path().join("plainroute.conf"), s).unwrap();
    let check = Command::new(env!("CARGO_BIN_EXE_plainroute"))
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(check.status.success(), "{check:?}");
}

#[test]
fn incomplete_migration_fails_and_requires_an_explicit_draft() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sample.conf");
    fs::write(
        &src,
        r#"server {
        server_name example.test;
        auth_basic "Private Area";
        location / {proxy_pass http://127.0.0.1:3000;}
    }"#,
    )
    .unwrap();
    for mode in [vec![], vec!["--check"], vec!["--draft"]] {
        let out = convert(&src, &mode);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains("auth_basic") && err.contains("line 3"),
            "{err}"
        );
        if mode.contains(&"--draft") {
            assert!(String::from_utf8_lossy(&out.stdout).contains("site example.test"));
        } else {
            assert!(out.stdout.is_empty());
        }
    }
}

#[test]
fn paired_tls_redirect_and_static_fallback_are_grouped_without_opening_resources() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("pair.conf");
    fs::write(
        &src,
        r#"
        server {
            listen 80; server_name api.test;
            if ($host = api.test) { return 301 https://$host$request_uri; }
            return 404;
        }
        server {
            listen 443 ssl; server_name api.test;
            ssl_certificate missing.pem; ssl_certificate_key missing.key;
            client_max_body_size 0;
            location / {
                proxy_pass http://app.invalid;
                proxy_set_header Host $http_host;
                proxy_set_header X-Trace abc;
                proxy_read_timeout 2m;
            }
        }
        server {
            listen 80 default_server; listen [::]:80 default_server ipv6only=on;
            server_name _; root public;
            location / { try_files $uri $uri/ =404; }
        }
    "#,
    )
    .unwrap();
    let out = convert(&src, &[]);
    assert!(out.status.success(), "{out:?}");
    let s = String::from_utf8(out.stdout).unwrap();
    for line in [
        "https missing.pem missing.key",
        "redirect https 301",
        "ip ipv4",
        "preserve_host on",
        "limit body unlimited",
        "request_header X-Trace abc",
        "timeout read 120s",
        "site * {",
        "http_only on",
        "static public index index.html",
    ] {
        assert!(s.contains(line), "missing {line}: {s}");
    }
    assert_eq!(s.matches("site api.test {").count(), 1);
}

#[test]
fn reject_ambiguous_malformed_or_unsafe_nginx_input() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("nginx.conf");
    for statement in [
        "include ../external.conf;",
        "include nginx.conf;",
        "server { listen 80; server_name good.test; root public;",
        "server { listen 80; server_name good.test; root public }",
        r#"server { server_name good.test; location / { proxy_pass "http://foo\ninclude BAD"; } }"#,
        "server { server_name good.test; location / { proxy_pass http://host/path; } }",
        "server { server_name good.test; location ~ /test { proxy_pass http://host; } }",
        "server { server_name good.test; location / { proxy_pass http://host; } access_log off; }",
        "server { server_name good.test; root public; } server { listen 81; server_name other.test; root public; }",
    ] {
        fs::write(&src, statement).unwrap();
        let out = convert(&src, &[]);
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "{statement} {out:?}"
        );
    }
}

#[test]
fn migration_limits_diagnostics_and_leaves_templates_inert() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("nginx.conf");
    let mut input = "unsupported value;\n".repeat(101);
    input.push_str(
        r#"server {
        server_name example.test;
        location / {
            proxy_set_header "${UNSET}" private;
            proxy_pass http://app.invalid;
        }
    }"#,
    );
    fs::write(&src, input).unwrap();
    let out = convert(&src, &["--draft"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let diagnostics = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(text.contains("migration_review_required") && !text.contains("UNSET"));
    assert!(
        diagnostics.contains("2 additional issue(s)") && !diagnostics.contains("private"),
        "{diagnostics}"
    );
    let candidate = dir.path().join("candidate.conf");
    fs::write(&candidate, &out.stdout).unwrap();
    let check = Command::new(env!("CARGO_BIN_EXE_plainroute"))
        .arg("check")
        .arg(candidate)
        .output()
        .unwrap();
    assert!(
        !check.status.success()
            && String::from_utf8_lossy(&check.stderr).contains("migration_review_required")
    );
}

#[test]
fn ambiguous_nginx_scopes_require_manual_review() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("nginx.conf");
    for (statement, diagnostic) in [
        (
            "server { listen 8080 default_server; listen 8081; server_name _; root public; }",
            "default_server",
        ),
        (
            "server { server_name api.test; proxy_set_header X-Global a; location / { proxy_set_header X-Site b; proxy_pass http://app; } }",
            "proxy_set_header",
        ),
        (
            "server { server_name api.test; location / { proxy_pass http://app; } location / { proxy_pass http://other; } }",
            "duplicate",
        ),
        (
            "server { server_name api.test; location / { proxy_pass http://app; } location /api/ { proxy_pass http://other; } location /api/ { proxy_pass http://third; } }",
            "duplicate",
        ),
        (
            "server { server_name api.test; root public; location / { try_files $uri $uri/ =404; } location / { } }",
            "duplicate",
        ),
    ] {
        fs::write(&src, statement).unwrap();
        let out = convert(&src, &["--check"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && out.stdout.is_empty() && error.contains(diagnostic),
            "{statement}: {error}"
        );
        let draft = convert(&src, &["--draft"]);
        assert!(!draft.status.success());
        assert!(String::from_utf8_lossy(&draft.stdout).contains("migration_review_required"));
    }
}
