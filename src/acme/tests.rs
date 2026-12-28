use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rcgen::{CertificateSigningRequestParams, generate_simple_self_signed};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig};
use serde_json::{Value, json};
use std::io::Cursor;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const DOMAIN: &str = "example.test";

fn settings() -> Settings {
    Settings {
        domain: DOMAIN.into(),
        email: "admin@example.test".into(),
        staging: true,
    }
}

// Exercise the same resolver as a real TCP handshake, including the ALPN
// and SNI values that rustls actually extracts from the wire.
fn selected(config: &ServerConfig, alpn: &[u8]) -> Option<Arc<CertifiedKey>> {
    selected_for(config, alpn, DOMAIN)
}

fn selected_for(
    config: &ServerConfig,
    alpn: &[u8],
    domain: &'static str,
) -> Option<Arc<CertifiedKey>> {
    let provider = rustls::crypto::CryptoProvider::get_default().unwrap();
    let mut client = ClientConfig::builder_with_provider(Arc::clone(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    client.alpn_protocols = vec![alpn.to_vec()];
    let mut client = ClientConnection::new(Arc::new(client), domain.try_into().unwrap()).unwrap();
    let mut wire = Vec::new();
    client.write_tls(&mut wire).unwrap();
    let mut acceptor = rustls::server::Acceptor::default();
    acceptor.read_tls(&mut Cursor::new(wire)).unwrap();
    let accepted = acceptor.accept().unwrap().unwrap();
    config.cert_resolver.resolve(accepted.client_hello())
}

fn issue(body: &[u8]) -> String {
    let signed: Value = serde_json::from_slice(body).unwrap();
    let bytes = URL_SAFE_NO_PAD
        .decode(signed["payload"].as_str().unwrap())
        .unwrap();
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    let der = URL_SAFE_NO_PAD
        .decode(request["csr"].as_str().unwrap())
        .unwrap();
    let mut csr = CertificateSigningRequestParams::from_der(&der.into()).unwrap();
    // A valid but deliberately old certificate immediately triggers renewal.
    let now = x509_parser::time::ASN1Time::now().to_datetime();
    csr.params.not_before = now - Duration::from_secs(3600);
    csr.params.not_after = now + Duration::from_secs(300);
    let ca = generate_simple_self_signed(vec!["ca.test".into()]).unwrap();
    csr.signed_by(&ca.cert, &ca.key_pair).unwrap().pem()
}

// Minimal loopback directory, no public DNS or Let's Encrypt account. Parse
// and sign the client's actual CSR so that key matching is exercised too.
async fn directory(socket: TcpListener, config: Arc<ServerConfig>, domain: &'static str) {
    let base = format!("http://{}", socket.local_addr().unwrap());
    let mut validated = false;
    let mut pem = String::new();
    loop {
        let (conn, _) = socket.accept().await.unwrap();
        let mut reader = BufReader::new(conn);
        let mut request = String::new();
        reader.read_line(&mut request).await.unwrap();
        let path = request.split_whitespace().nth(1).unwrap();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line.trim().is_empty() {
                break;
            }
            if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        let reply = match path {
            "/directory" => json!({
                "newNonce":format!("{base}/nonce"),
                "newAccount":format!("{base}/account"),
                "newOrder":format!("{base}/new")
            })
            .to_string(),
            "/nonce" => String::new(),
            "/account" => "{}".into(),
            "/new" => json!({
                "status":"pending",
                "authorizations":[format!("{base}/auth")],
                "finalize":format!("{base}/finalize")
            })
            .to_string(),
            "/auth" => json!({
                "status":if validated {"valid"} else {"pending"},
                "identifier":{"type":"dns","value":domain},
                "challenges":[{
                    "type":"tls-alpn-01",
                    "url":format!("{base}/challenge"),
                    "token":"mockChallenge"
                }]
            })
            .to_string(),
            "/challenge" => {
                let challenge = selected_for(&config, b"acme-tls/1", domain).unwrap();
                let (_, cert) = x509_parser::parse_x509_certificate(&challenge.cert[0]).unwrap();
                assert!(
                    cert.extensions()
                        .iter()
                        .any(|e| { e.critical && e.oid.to_id_string() == "1.3.6.1.5.5.7.1.31" })
                );
                assert!(selected_for(&config, b"http/1.1", domain).is_none());
                validated = true;
                "{}".into()
            }
            "/order" if validated => json!({
                "status":"ready",
                "authorizations":[],
                "finalize":format!("{base}/finalize")
            })
            .to_string(),
            "/finalize" if validated => {
                pem = issue(&body);
                json!({
                    "status":"valid",
                    "authorizations":[],
                    "finalize":format!("{base}/finalize"),
                    "certificate":format!("{base}/cert")
                })
                .to_string()
            }
            "/cert" if !pem.is_empty() => pem.clone(),
            _ => panic!("unexpected ACME path {path}"),
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nLocation: {base}/order\r\nReplay-Nonce: abc123\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        if path == "/cert" {
            return;
        }
    }
}

#[tokio::test]
async fn issues_via_tls_alpn_and_retains_the_certificate_when_renewal_fails() {
    pingora::tls::install_default_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let cache = Cache {
        directory: dir.path().to_owned(),
        active: Arc::default(),
    };
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut state = AcmeConfig::new([DOMAIN])
        .directory(format!("http://{}/directory", socket.local_addr().unwrap()))
        .cache(cache.clone())
        .state();
    let resolver = Arc::new(Resolver {
        challenge: state.resolver(),
        active: Arc::clone(&cache.active),
    });
    let config = crate::tls::server(crate::tls::Certificates {
        auto: std::collections::HashMap::from([(DOMAIN.into(), resolver)]),
        ..Default::default()
    })
    .unwrap();
    let ca = tokio::spawn(directory(socket, config.clone(), DOMAIN));
    fn next(
        state: &mut AcmeState<io::Error>,
    ) -> tokio::time::Timeout<futures_util::stream::Next<'_, AcmeState<io::Error>>> {
        tokio::time::timeout(Duration::from_secs(10), state.next())
    }
    assert!(matches!(
        next(&mut state).await.unwrap().unwrap().unwrap(),
        EventOk::AccountCacheStore
    ));
    assert!(matches!(
        next(&mut state).await.unwrap().unwrap().unwrap(),
        EventOk::DeployedNewCert
    ));
    ca.await.unwrap();
    assert!(matches!(
        next(&mut state).await.unwrap().unwrap().unwrap(),
        EventOk::CertCacheStore
    ));
    assert!(selected(&config, b"acme-tls/1").is_none());
    let original = selected(&config, b"h2").unwrap();
    let saved = cache.read("cert.pem").await.unwrap().unwrap();
    // The local directory has closed. The renewal attempt must leave both
    // the in-memory key and the last usable on-disk bundle untouched.
    assert!(matches!(
        next(&mut state).await.unwrap().unwrap(),
        Err(EventError::Order(_))
    ));
    assert!(
        cache
            .store_cert(&[DOMAIN.into()], "", b"bad renewal")
            .await
            .is_err()
    );
    assert_eq!(saved, cache.read("cert.pem").await.unwrap().unwrap());
    assert!(Arc::ptr_eq(
        &original,
        &selected(&config, b"http/1.1").unwrap()
    ));
    let restored = Automatic::with_cache(settings(), dir.path().to_owned()).unwrap();
    assert_eq!(
        restored
            .resolver
            .active
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .cert,
        original.cert
    );
    let reused = Automatic::prepare(settings(), dir.path(), Some(&restored)).unwrap();
    assert!(Arc::ptr_eq(&restored, &reused));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in ["cert.pem", "account.key"] {
            let mode = std::fs::metadata(dir.path().join(file))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
    }
}

#[tokio::test]
async fn issues_two_sni_certificates_and_reloads_only_changed_domains() {
    pingora::tls::install_default_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let domains = [DOMAIN, "alias.test"];
    let mut certificates = crate::tls::Certificates::default();
    let mut clients = HashMap::new();
    let mut servers = Vec::new();
    for domain in domains {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cache = Cache {
            directory: dir.path().join(domain),
            active: Arc::default(),
        };
        let state = AcmeConfig::new([domain])
            .directory(format!("http://{}/directory", socket.local_addr().unwrap()))
            .cache(cache.clone())
            .state();
        let resolver = Arc::new(Resolver {
            challenge: state.resolver(),
            active: cache.active,
        });
        certificates.auto.insert(domain.into(), resolver.clone());
        clients.insert(
            domain.into(),
            Arc::new(Automatic {
                settings: Settings {
                    domain: domain.into(),
                    ..settings()
                },
                resolver,
                pending: Mutex::new(Some(state)),
            }),
        );
        servers.push((domain, socket));
    }
    let config = crate::tls::server(certificates).unwrap();
    let tasks: Vec<_> = servers
        .into_iter()
        .map(|(domain, socket)| tokio::spawn(directory(socket, config.clone(), domain)))
        .collect();
    let mut renewals = Renewals::default();
    renewals.update(&clients);
    tokio::time::timeout(Duration::from_secs(15), async {
        for task in tasks {
            task.await.unwrap();
        }
        for domain in domains {
            while selected_for(&config, b"h2", domain).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let path = dir.path().join(domain).join("cert.pem");
            let key = crate::tls::load(&path, &path, Some(domain)).unwrap();
            assert_eq!(
                selected_for(&config, b"http/1.1", domain).unwrap().cert,
                key.cert
            );
            assert!(selected_for(&config, b"acme-tls/1", domain).is_none());
        }
    })
    .await
    .unwrap();
    assert_ne!(
        selected(&config, b"h2").unwrap().cert,
        selected_for(&config, b"h2", domains[1]).unwrap().cert
    );
    assert!(selected_for(&config, b"h2", "unknown.test").is_none());
    let first = renewals.0[DOMAIN].1.id();
    let second = renewals.0[domains[1]].1.id();
    renewals.update(&clients);
    assert_eq!(renewals.0[domains[1]].1.id(), second);
    clients.remove(domains[1]);
    renewals.update(&clients);
    assert_eq!(renewals.0.len(), 1);
    assert_eq!(renewals.0[DOMAIN].1.id(), first);
}
