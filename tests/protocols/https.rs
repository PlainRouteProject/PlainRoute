use super::{Proxy, connect, get};
use rcgen::generate_simple_self_signed;
use std::fs;

#[test]
fn https_upstream_and_probes_verify_both_certificate_and_server_name() {
    let identity = generate_simple_self_signed(vec!["origin.test".into()]).unwrap();
    let origin = Proxy::with_files("tls cert.pem key.pem\nroute * / -> static site", |dir| {
        fs::write(dir.join("cert.pem"), identity.cert.pem()).unwrap();
        fs::write(dir.join("key.pem"), identity.key_pair.serialize_pem()).unwrap();
        fs::create_dir(dir.join("site")).unwrap();
        fs::write(dir.join("site/index.html"), "secure backend").unwrap();
        fs::write(dir.join("site/ready"), "ok").unwrap();
    });
    let config = |options: &str| {
        format!(
            "pool api {{\nserver https://127.0.0.1:{} {options}\nhealth /ready every 100ms\n}}\nroute * / -> api",
            origin.port
        )
    };
    let trusted = "sni origin.test ca cert.pem";
    let proxy = Proxy::with_files(&config(trusted), |dir| {
        fs::write(dir.join("cert.pem"), identity.cert.pem()).unwrap();
    });
    proxy.wait_for_health(origin.port, "healthy", 1);
    let mut client = connect(proxy.port);
    assert_eq!(get(&mut client, "/").body, b"secure backend");

    proxy.rewrite(0, &config(&format!("{trusted} h2")));
    proxy.control("reload", true);
    proxy.wait_for_health(origin.port, "healthy", 2);
    assert_eq!(get(&mut client, "/").body, b"secure backend");

    // Replacing a CA must invalidate readiness and authenticated connections.
    fs::write(
        proxy.directory.path().join("cert.pem"),
        generate_simple_self_signed(vec!["origin.test".into()])
            .unwrap()
            .cert
            .pem(),
    )
    .unwrap();
    proxy.control("reload", true);
    proxy.wait_for_health(origin.port, "unhealthy", 1);
    assert!(
        get(&mut connect(proxy.port), "/")
            .first_line
            .contains(" 503 ")
    );

    fs::write(proxy.directory.path().join("cert.pem"), identity.cert.pem()).unwrap();
    for (count, options) in ["sni wrong.test ca cert.pem", "sni origin.test"]
        .iter()
        .enumerate()
    {
        proxy.rewrite(0, &config(options));
        proxy.control("reload", true);
        proxy.wait_for_health(origin.port, "unhealthy", count + 2);
        assert!(
            get(&mut connect(proxy.port), "/")
                .first_line
                .contains(" 503 ")
        );
    }
    for options in ["sni wrong.test ca cert.pem", "sni origin.test"] {
        proxy.rewrite(
            0,
            &format!("route * / -> https://127.0.0.1:{} {options}", origin.port),
        );
        proxy.control("reload", true);
        let response = get(&mut connect(proxy.port), "/");
        assert!(
            response.first_line.contains(" 502 "),
            "{}, {}",
            response.first_line,
            proxy.stderr()
        );
    }
}

#[test]
fn malformed_ca_rejects_configuration_before_a_connection_is_attempted() {
    let proxy = Proxy::with_routes("route * / -> http://127.0.0.1:8000");
    proxy.rewrite(0, "route * / -> https://127.0.0.1 ca cert.pem");
    for data in [
        "",
        "-----BEGIN CERTIFICATE-----\nYWJjZA==\n-----END CERTIFICATE-----\n",
    ] {
        fs::write(proxy.directory.path().join("cert.pem"), data).unwrap();
        let err = proxy.control("check", false);
        assert!(
            err.contains("line 2") && err.contains("upstream CA"),
            "{err}"
        );
    }
}
