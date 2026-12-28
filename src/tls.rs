use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use pingora::listeners::tls::Acceptor;
use pingora::protocols::l4::stream::Stream;
use pingora::protocols::{ALPN, Ssl};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use rustls::server::{ClientHello, ParsedCertificate, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::sync::watch;
use tokio::time::timeout;

#[derive(Debug, Default)]
pub struct Certificates {
    pub default: Option<Arc<CertifiedKey>>,
    pub by_name: HashMap<String, Arc<CertifiedKey>>,
    pub auto: HashMap<String, Arc<crate::acme::Resolver>>,
    pub auto_default: Option<String>,
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name().map(str::to_ascii_lowercase);
        let named = name.as_ref().and_then(|n| self.auto.get(n));
        if rustls_acme::is_tls_alpn_challenge(&hello) {
            return named?.resolve(hello);
        }
        if let Some(resolver) = named {
            return resolver.resolve(hello);
        }
        if let Some(key) = name.as_ref().and_then(|n| self.by_name.get(n)) {
            return Some(Arc::clone(key));
        }
        self.auto_default
            .as_ref()
            .and_then(|n| self.auto.get(n))
            .and_then(|r| r.resolve(hello))
            .or_else(|| self.default.clone())
    }
}

pub fn load(
    cert_path: &Path,
    key_path: &Path,
    name: Option<&str>,
) -> Result<Arc<CertifiedKey>, String> {
    let chain = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| format!("cannot read certificate {}: {e}", cert_path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| format!("invalid PEM certificate in {}", cert_path.display()))?;
    if chain.is_empty() {
        return Err(format!("no PEM certificates in {}", cert_path.display()));
    }
    for cert in &chain {
        ParsedCertificate::try_from(cert)
            .map_err(|_| format!("invalid certificate in {}", cert_path.display()))?;
    }
    if let Some(name) = name {
        let host = ServerName::try_from(name).map_err(|_| format!("invalid name {name}"))?;
        let leaf =
            ParsedCertificate::try_from(&chain[0]).map_err(|_| "invalid leaf certificate")?;
        rustls::client::verify_server_name(&leaf, &host)
            .map_err(|_| format!("certificate {} does not cover {name}", cert_path.display()))?;
    }

    // PEM parse errors can include the offending bytes. Keep them out of logs.
    let key = PrivateKeyDer::from_pem_file(key_path).map_err(|err| match err {
        rustls::pki_types::pem::Error::Io(e) => {
            format!("cannot read key {}: {e}", key_path.display())
        }
        _ => format!(
            "expected an unencrypted PEM private key in {}",
            key_path.display()
        ),
    })?;
    // The check command also runs before Pingora initializes its TLS provider.
    pingora::tls::install_default_crypto_provider();
    let provider = rustls::crypto::CryptoProvider::get_default()
        .ok_or("could not initialize the TLS provider")?;
    CertifiedKey::from_der(chain, key, provider)
        .map(Arc::new)
        .map_err(|e| {
            format!(
                "invalid certificate or private key ({} and {}): {e}",
                cert_path.display(),
                key_path.display()
            )
        })
}

pub fn server(certificates: Certificates) -> Result<Arc<ServerConfig>, String> {
    pingora::tls::install_default_crypto_provider();
    let provider = rustls::crypto::CryptoProvider::get_default()
        .ok_or("could not initialize the TLS provider")?;
    let auto = !certificates.auto.is_empty();
    let mut config = ServerConfig::builder_with_provider(Arc::clone(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("protocol configuration failed: {e}"))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(certificates));
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    if auto {
        config.alpn_protocols.push(b"acme-tls/1".to_vec());
    }
    Ok(Arc::new(config))
}

pub async fn accept(
    acceptor: &Acceptor,
    stream: Stream,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<pingora::protocols::Stream> {
    tokio::select! {
        _ = shutdown.changed() => None,
        result = timeout(Duration::from_secs(10), acceptor.tls_handshake(stream)) => {
            match result {
                // TLS-ALPN-01 only needs the handshake. Never route challenge
                // sessions into the HTTP application.
                Ok(Ok(stream)) if matches!(stream.selected_alpn_proto(), Some(ALPN::Custom(_))) => None,
                Ok(Ok(stream)) => Some(Box::new(stream)),
                Ok(Err(_)) | Err(_) => None,
            }
        }
    }
}
