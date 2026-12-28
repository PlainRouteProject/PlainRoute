//! One automatic default certificate, issued with TLS-ALPN-01. The ACME
//! client manages the order and renewal schedule. Only validated, persisted
//! keys become visible to ordinary HTTP clients.
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_acme::{
    AccountCache, AcmeConfig, AcmeState, CertCache, EventError, EventOk, ResolvesServerCertAcme,
};
use tokio::task::JoinSet;

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq)]
pub struct Settings {
    pub domain: String,
    pub email: String,
    pub staging: bool,
}

#[derive(Debug)]
pub struct Automatic {
    settings: Settings,
    pub resolver: Arc<Resolver>,
    // A validated configuration may be discarded, for example after a failed
    // bind. Don't start an order until every listener is ready.
    pending: Mutex<Option<AcmeState<io::Error>>>,
}

type Active = Arc<RwLock<Option<Arc<CertifiedKey>>>>;

#[derive(Debug)]
pub struct Resolver {
    challenge: Arc<ResolvesServerCertAcme>,
    active: Active,
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if rustls_acme::is_tls_alpn_challenge(&hello) {
            self.challenge.resolve(hello)
        } else {
            self.active.read().unwrap().clone()
        }
    }
}

impl Automatic {
    pub fn prepare(
        settings: Settings,
        dir: &Path,
        previous: Option<&Arc<Self>>,
    ) -> Result<Arc<Self>, String> {
        if let Some(old) = previous
            && old.settings == settings
        {
            return Ok(Arc::clone(old));
        }
        let root = std::env::var_os("PLAINROUTE_ACME_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join(".plainroute-acme"));
        let directory = root
            .join(if settings.staging {
                "staging"
            } else {
                "production"
            })
            .join(format!("d-{}", settings.domain));
        Self::with_cache(settings, directory)
    }

    fn with_cache(settings: Settings, directory: PathBuf) -> Result<Arc<Self>, String> {
        // Load before publishing the new snapshot, so even the first
        // connection after a restart can use the last valid certificate.
        let path = directory.join("cert.pem");
        let cached = path
            .try_exists()
            .map_err(|e| format!("cannot open ACME cache: {e}"))?
            .then(|| crate::tls::load(&path, &path, Some(&settings.domain)))
            .transpose()?;
        let active = Arc::new(RwLock::new(cached));
        let cache = Cache {
            directory,
            active: Arc::clone(&active),
        };
        let state = AcmeConfig::new([&settings.domain])
            .contact_push(format!("mailto:{}", settings.email))
            .directory_lets_encrypt(!settings.staging)
            .cache(cache)
            .state();
        let resolver = Arc::new(Resolver {
            challenge: state.resolver(),
            active,
        });
        Ok(Arc::new(Self {
            settings,
            resolver,
            pending: Mutex::new(Some(state)),
        }))
    }
}

pub fn update(automatic: Option<&Arc<Automatic>>, renewals: &mut JoinSet<()>) {
    while renewals.try_join_next().is_some() {}
    let Some(auto) = automatic else {
        renewals.abort_all();
        return;
    };
    let Some(mut state) = auto.pending.lock().unwrap().take() else {
        // An unrelated reload must not restart account registration, lose an
        // in-progress challenge, or reset the retry timer.
        return;
    };
    renewals.abort_all();
    let domain = auto.settings.domain.clone();
    renewals.spawn(async move {
        while let Some(event) = state.next().await {
            // Do not log raw ACME responses or key material.
            let message = match event {
                Ok(EventOk::CertCacheStore) => "certificate installed",
                Ok(EventOk::DeployedCachedCert) => "loaded cached certificate",
                Ok(EventOk::DeployedNewCert | EventOk::AccountCacheStore) => continue,
                Err(EventError::Order(_)) => "order failed, will retry",
                Err(EventError::CertCacheStore(_)) => {
                    "cannot validate or persist new certificate, previous certificate retained"
                }
                Err(EventError::CertCacheLoad(_) | EventError::CachedCertParse(_)) => {
                    "cannot load cached certificate"
                }
                Err(EventError::AccountCacheLoad(_) | EventError::AccountCacheStore(_)) => {
                    "cannot read or write account cache"
                }
                Err(EventError::NewCertParse(_)) => "invalid certificate received",
            };
            eprintln!("ACME {domain}: {message}");
        }
    });
}

#[derive(Clone)]
struct Cache {
    directory: PathBuf,
    active: Active,
}

impl Cache {
    async fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        loop {
            match tokio::fs::read(self.directory.join(name)).await {
                Ok(data) => return Ok(Some(data)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                // A transient read failure must not create another account.
                Err(e) => self.retry(name, e.kind()).await,
            }
        }
    }

    async fn retry(&self, name: &str, error: io::ErrorKind) {
        eprintln!(
            "ACME cache {}: {error}, retrying in 60s",
            self.directory.join(name).display()
        );
        tokio::time::sleep(Duration::from_secs(60)).await;
    }

    async fn store(
        &self,
        name: &'static str,
        data: &[u8],
        domain: Option<String>,
    ) -> io::Result<()> {
        loop {
            match self.persist(name, data, domain.clone()).await {
                // The ACME library schedules its next renewal before calling
                // the cache. Retry the same bundle after transient storage
                // failures instead of waiting for the next renewal window.
                Err(e) if e.kind() != io::ErrorKind::InvalidData => {
                    self.retry(name, e.kind()).await
                }
                result => return result,
            }
        }
    }

    async fn persist(
        &self,
        name: &'static str,
        data: &[u8],
        domain: Option<String>,
    ) -> io::Result<()> {
        let directory = self.directory.clone();
        let data = data.to_vec();
        let key = tokio::task::spawn_blocking(move || {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&directory)?;
            let mut file = tempfile::NamedTempFile::new_in(&directory)?;
            file.write_all(&data)?;
            file.as_file().sync_all()?;
            let key = domain
                .map(|name| {
                    let key = crate::tls::load(file.path(), file.path(), Some(&name))
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    if !x509_parser::parse_x509_certificate(&key.cert[0])
                        .is_ok_and(|(_, cert)| cert.validity().is_valid())
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid validity period",
                        ));
                    }
                    Ok::<_, io::Error>(key)
                })
                .transpose()?;
            file.persist(directory.join(name))
                .map_err(|err| err.error)?;
            Ok::<_, io::Error>(key)
        })
        .await??;
        if let Some(key) = key {
            *self.active.write().unwrap() = Some(key);
        }
        Ok(())
    }
}

#[async_trait]
impl AccountCache for Cache {
    type EA = io::Error;
    async fn load_account(&self, _: &[String], _: &str) -> io::Result<Option<Vec<u8>>> {
        self.read("account.key").await
    }
    async fn store_account(&self, _: &[String], _: &str, account: &[u8]) -> io::Result<()> {
        self.store("account.key", account, None).await
    }
}

#[async_trait]
impl CertCache for Cache {
    type EC = io::Error;
    async fn load_cert(&self, _: &[String], _: &str) -> io::Result<Option<Vec<u8>>> {
        self.read("cert.pem").await
    }
    async fn store_cert(&self, domains: &[String], _: &str, cert: &[u8]) -> io::Result<()> {
        self.store("cert.pem", cert, Some(domains[0].clone())).await
    }
}
