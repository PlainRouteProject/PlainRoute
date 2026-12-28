use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use pingora::listeners::tls::Acceptor;
use pingora::protocols::l4::stream::Stream;
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use rustls::server::ParsedCertificate;
use tokio::sync::watch;
use tokio::time::timeout;

pub fn load(cert_path: &Path, key_path: &Path) -> Result<Arc<ServerConfig>, String> {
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
    let mut config = ServerConfig::builder_with_provider(Arc::clone(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("protocol configuration failed: {e}"))?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| {
            format!(
                "invalid certificate or private key ({} and {}): {e}",
                cert_path.display(),
                key_path.display()
            )
        })?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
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
                Ok(Ok(stream)) => Some(Box::new(stream)),
                Ok(Err(_)) | Err(_) => None,
            }
        }
    }
}
