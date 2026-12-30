use super::*;
use argon2::password_hash::{PasswordHasher, SaltString};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::json;

fn request(proxy: &Proxy, path: &str, headers: &str, code: u16) -> Message {
    let resp = send(
        &mut connect(proxy.port),
        &format!("GET {path} HTTP/1.1\r\nHost: example.test\r\n{headers}\r\n"),
    );
    assert!(
        resp.first_line.contains(&format!(" {code} ")),
        "{} {}",
        resp.first_line,
        proxy.stderr()
    );
    resp
}

fn password_file(password: &str) -> String {
    let salt = SaltString::encode_b64(b"fixed test salt").unwrap();
    let hash = argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        argon2::Params::new(8192, 2, 1, None).unwrap(),
    )
    .hash_password(password.as_bytes(), &salt)
    .unwrap()
    .to_string();
    format!("operator:{hash}\n")
}

fn write_site(dir: &std::path::Path) {
    fs::create_dir(dir.join("public")).unwrap();
    fs::write(dir.join("public/index.html"), "welcome").unwrap();
}

#[test]
fn basic_protects_static_files_and_invalid_reload_preserves_previous_credentials() {
    let config = "site example.test {\n auth basic users\n static public\n}";
    let proxy = Proxy::with_files(config, |dir| {
        write_site(dir);
        fs::write(dir.join("users"), password_file("test:secret")).unwrap();
    });
    let missing = request(&proxy, "/", "", 401);
    assert!(missing.headers["www-authenticate"].starts_with("Basic "));
    assert_eq!(missing.headers["cache-control"], "no-store");
    let good = format!(
        "Authorization: Basic {}\r\n",
        STANDARD.encode("operator:test:secret")
    );
    let bad = format!(
        "Authorization: Basic {}\r\n",
        STANDARD.encode("operator:wrong")
    );
    request(&proxy, "/", &bad, 401);
    request(&proxy, "/", &good.repeat(2), 403);
    assert_eq!(request(&proxy, "/", &good, 200).body, b"welcome");
    let users = proxy.directory.path().join("users");
    fs::write(&users, "operator:INVALID_PASSWORD").unwrap();
    let error = proxy.control("reload", false);
    assert!(!error.contains("INVALID_PASSWORD"));
    request(&proxy, "/", &good, 200);
    fs::write(users, password_file("updated")).unwrap();
    proxy.control("reload", true);
    request(&proxy, "/", &good, 401);
}

fn test_key() -> (EncodingKey, String) {
    let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let raw = pair.public_key_raw();
    let set = json!({"keys":[{"kid":"k1","alg":"ES256","kty":"EC","crv":"P-256","use":"sig",
      "x":URL_SAFE_NO_PAD.encode(&raw[1..33]),"y":URL_SAFE_NO_PAD.encode(&raw[33..])}]});
    (
        EncodingKey::from_ec_der(&pair.serialize_der()),
        set.to_string(),
    )
}

fn bearer(key: &EncodingKey, claims: &serde_json::Value, kid: &str) -> String {
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(kid.to_owned());
    let token = jsonwebtoken::encode(&header, claims, key).unwrap();
    format!("Authorization: Bearer {token}\r\n")
}

fn valid_claims() -> serde_json::Value {
    json!({"iss":"https://issuer.test","aud":["api","other"],"exp":jsonwebtoken::get_current_timestamp()+3600})
}

#[test]
fn jwt_requires_signing_key_and_scoped_time_valid_claims() {
    let (key, jwks) = test_key();
    let proxy = Proxy::with_files(
        "site example.test {\n auth jwt keys.json issuer https://issuer.test audience api\n static public\n}",
        |dir| {
            write_site(dir);
            fs::write(dir.join("keys.json"), jwks).unwrap();
        },
    );
    assert_eq!(
        request(&proxy, "/", "", 401).headers["www-authenticate"],
        "Bearer"
    );
    request(&proxy, "/", &bearer(&key, &valid_claims(), "k1"), 200);
    request(&proxy, "/", &bearer(&key, &valid_claims(), "missing"), 401);
    request(
        &proxy,
        "/",
        &bearer(&test_key().0, &valid_claims(), "k1"),
        401,
    );
    for (field, val) in [
        ("iss", json!("someone-else")),
        ("aud", json!("wrong")),
        ("exp", json!(1)),
        ("nbf", json!(jsonwebtoken::get_current_timestamp() + 900)),
        ("iss", json!(["https://issuer.test"])),
    ] {
        let mut claims = valid_claims();
        claims[field] = val;
        request(&proxy, "/", &bearer(&key, &claims, "k1"), 401);
    }
    for field in ["iss", "exp", "aud"] {
        let mut claims = valid_claims();
        claims.as_object_mut().unwrap().remove(field);
        request(&proxy, "/", &bearer(&key, &claims, "k1"), 401);
    }
}

fn mock(responses: Vec<(u16, String)>) -> (u16, mpsc::Receiver<Message>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for (code, body) in responses {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut s = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5))
                    }
                    _ => return,
                }
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let req = read_message(&mut BufReader::new(&s));
            write!(
                s,
                "HTTP/1.1 {code} Response\r\nCache-Control: public, max-age=60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            if tx.send(req).is_err() {
                return;
            }
        }
    });
    (port, rx)
}

#[test]
fn jwt_fetches_only_the_configured_jwks_and_reuses_it() {
    let (key, jwks) = test_key();
    let (port, requests) = mock(vec![(200, jwks)]);
    let auth =
        format!("auth jwt http://127.0.0.1:{port}/keys issuer https://issuer.test audience api");
    let proxy = Proxy::with_files(
        &format!("workers 2\nsite example.test {{\n {auth}\n static public\n}}"),
        write_site,
    );
    let good = bearer(&key, &valid_claims(), "k1");
    request(&proxy, "/", &good, 200);
    let fetch = requests.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(fetch.first_line.starts_with("GET /keys "));
    assert!(!fetch.headers.contains_key("authorization"));
    request(&proxy, "/", &good, 200);
    proxy.control("reload", true);
    request(&proxy, "/", &good, 503);
}

#[test]
fn forward_authorizes_each_request_and_never_relays_untrusted_identity_to_the_verifier() {
    let (port, requests) = mock([204, 403, 401, 502].map(|s| (s, String::new())).to_vec());
    let (origin, upstream) = mock(vec![(200, "allowed".to_owned())]);
    let proxy = Proxy::with_routes(&format!(
        "cache 30s\nsite example.test {{\n auth forward http://127.0.0.1:{port}/auth\n proxy http://127.0.0.1:{origin}\n}}"
    ));
    let headers = "Authorization: Bearer test_token\r\nCookie: session=xyz\r\nX-Forwarded-Uri: /spoof\r\nX-Forwarded-Host: bogus\r\nX-Auth-User: forged\r\n";
    assert_eq!(request(&proxy, "/items?q=1", headers, 200).body, b"allowed");
    let req = requests.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(req.first_line.starts_with("GET /auth "));
    for (name, value) in [
        ("authorization", "Bearer test_token"),
        ("cookie", "session=xyz"),
        ("x-forwarded-uri", "/items?q=1"),
        ("x-forwarded-method", "GET"),
        ("x-forwarded-proto", "http"),
        ("x-forwarded-host", "example.test"),
    ] {
        assert_eq!(req.headers[name], value);
    }
    assert!(!req.headers.contains_key("x-auth-user"));
    assert!(
        !upstream
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .headers
            .contains_key("authorization")
    );
    for code in [403, 401, 503, 503] {
        request(&proxy, "/items?q=1", headers, code);
    }
}

#[test]
fn route_auth_is_checked_on_every_request_and_protected_content_is_private() {
    let (port, checks) = mock([204, 204, 403].map(|s| (s, String::new())).to_vec());
    let (origin, upstream) = mock(vec![(200, "first".into()), (200, "second".into())]);
    let proxy = Proxy::with_files(
        &format!(
            "cache 30s\nsite example.test {{\n route /private {{\n auth forward http://127.0.0.1:{port}/auth\n proxy http://127.0.0.1:{origin}\n }}\n static public\n}}"
        ),
        write_site,
    );
    assert_eq!(request(&proxy, "/", "", 200).body, b"welcome");
    for path in [
        "/%70rivate",
        "/foo/../private",
        "//private",
        "/private%2fother",
    ] {
        request(&proxy, path, "", 400);
    }
    let mut client = connect(proxy.port);
    for expected in [b"first".as_slice(), b"second".as_slice()] {
        let response = get(&mut client, "/private");
        assert_eq!(response.body, expected);
        assert!(upstream.recv_timeout(Duration::from_secs(2)).is_ok());
    }
    assert!(get(&mut client, "/private").first_line.contains(" 403 "));
    for _ in 0..3 {
        let req = checks.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(req.headers["x-forwarded-uri"], "/private");
    }
}
