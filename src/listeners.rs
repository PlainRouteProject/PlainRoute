use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use rustls::ServerConfig;

use crate::{acme, tls};

#[derive(Debug)]
pub struct Listeners {
    pub addresses: Vec<(SocketAddr, bool)>,
    pub tls: Option<Arc<ServerConfig>>,
    pub automatic: HashMap<String, Arc<acme::Automatic>>,
    // The local port on an existing keep-alive connection is the real port,
    // even if the configuration asked the OS to choose it with :0.
    bound: OnceLock<Vec<(SocketAddr, bool)>>,
}

impl Listeners {
    pub fn bound(&self) -> &[(SocketAddr, bool)] {
        self.bound.get().unwrap_or(&self.addresses)
    }

    pub fn set_bound(&self, sockets: Vec<(SocketAddr, bool)>) {
        self.bound.set(sockets).expect("listeners bound twice");
    }

    pub fn requires_tls(&self, local: Option<&SocketAddr>) -> bool {
        if self.tls.is_none() {
            return false;
        }
        // Reject plaintext keep-alives on retired or upgraded addresses.
        !self.bound().iter().any(|(addr, secure)| {
            !secure
                && local.is_some_and(|local| {
                    addr == local
                        || (addr.ip().is_unspecified()
                            && addr.is_ipv4() == local.is_ipv4()
                            && addr.port() == local.port())
                })
        })
    }
}

#[derive(Default)]
pub struct Builder {
    binds: Vec<(usize, SocketAddr, Option<bool>)>,
    default: Option<DefaultCertificate>,
    names: HashMap<String, Files>,
    managed: HashMap<String, acme::Settings>,
}

struct Files {
    line: usize,
    cert: String,
    key: String,
}

impl Files {
    fn new(line: usize, cert: &str, key: &str) -> Self {
        Self {
            line,
            cert: cert.into(),
            key: key.into(),
        }
    }

    fn load(
        &self,
        dir: &Path,
        name: Option<&str>,
    ) -> Result<Arc<rustls::sign::CertifiedKey>, String> {
        tls::load(&dir.join(&self.cert), &dir.join(&self.key), name)
            .map_err(|error| format!("line {}: TLS {error}", self.line))
    }
}

enum DefaultCertificate {
    Files(Files),
    Auto(acme::Settings),
}

pub fn valid_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && matches!(
            rustls::pki_types::ServerName::try_from(name),
            Ok(rustls::pki_types::ServerName::DnsName(_))
        )
}

pub fn validate_email(email: &str, line: usize) -> Result<(), String> {
    if !email.split_once('@').is_some_and(|(local, host)| {
        !local.is_empty()
            && local
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+_-".contains(&b))
            && valid_name(host)
    }) {
        return Err(format!("line {line}: invalid ACME contact email"));
    }
    Ok(())
}

impl Builder {
    pub fn site_certificate(
        &mut self,
        line: usize,
        name: &str,
        args: &[&str],
        contact: Option<&str>,
    ) -> Result<(), String> {
        match args {
            ["auto", rest @ ..] => {
                let (rest, staging) = match rest {
                    [rest @ .., "staging"] => (rest, true),
                    _ => (rest, false),
                };
                let email = match rest {
                    [] => contact.unwrap_or_default(),
                    [mail] => {
                        validate_email(mail, line)?;
                        mail
                    }
                    _ => {
                        return Err(format!(
                            "line {line}: expected https auto [email] [staging]"
                        ));
                    }
                };
                let domain = name.to_ascii_lowercase();
                if !valid_name(name)
                    || !name.contains('.')
                    || self.names.contains_key(&domain)
                    || self.managed.contains_key(&domain)
                {
                    return Err(format!(
                        "line {line}: invalid or duplicate ACME domain {name}"
                    ));
                }
                self.managed.insert(
                    domain.clone(),
                    acme::Settings {
                        domain,
                        email: email.into(),
                        staging,
                    },
                );
                Ok(())
            }
            [cert, key] => self.parse(line, &["sni", name, cert, key]),
            _ => Err(format!(
                "line {line}: expected https auto [email] [staging] or https <chain.pem> <key.pem>"
            )),
        }
    }

    pub fn site_defaults(&mut self) {
        if self.binds.is_empty() {
            self.binds.push((0, ([0, 0, 0, 0], 80).into(), Some(false)));
            if self.has_cert() {
                self.binds.push((0, ([0, 0, 0, 0], 443).into(), Some(true)));
            }
        }
    }

    fn has_cert(&self) -> bool {
        self.default.is_some() || !self.names.is_empty() || !self.managed.is_empty()
    }

    pub fn parse(&mut self, line: usize, parts: &[&str]) -> Result<(), String> {
        match parts {
            ["listen", address] | ["listen", address, "http" | "https"] => {
                let addr = address
                    .parse()
                    .map_err(|_| format!("line {line}: listen must be an IP address and port"))?;
                self.binds
                    .push((line, addr, parts.get(2).map(|p| *p == "https")));
            }
            ["listen", ..] => {
                return Err(format!(
                    "line {line}: expected listen <ip:port> [http|https]"
                ));
            }
            ["tls", ..] if self.default.is_some() => {
                return Err(format!("line {line}: duplicate tls directive"));
            }
            ["tls", "auto", domain, email] | ["tls", "auto", domain, email, "staging"] => {
                if !valid_name(domain) || !domain.contains('.') {
                    return Err(format!("line {line}: invalid ACME domain"));
                }
                validate_email(email, line)?;
                self.default = Some(DefaultCertificate::Auto(acme::Settings {
                    domain: domain.to_ascii_lowercase(),
                    email: email.to_string(),
                    staging: parts.len() == 5,
                }));
            }
            ["tls", cert, key] if *cert != "auto" => {
                self.default = Some(DefaultCertificate::Files(Files::new(line, cert, key)))
            }
            ["tls", ..] => {
                return Err(format!(
                    "line {line}: expected tls <certificate.pem> <key.pem> or tls auto <domain> <email> [staging]"
                ));
            }
            ["sni", name, cert, key] => {
                if !valid_name(name) {
                    return Err(format!("line {line}: invalid sni domain {name}"));
                }
                if self
                    .names
                    .insert(name.to_ascii_lowercase(), Files::new(line, cert, key))
                    .is_some()
                {
                    return Err(format!("line {line}: duplicate sni name {name}"));
                }
            }
            _ => {
                return Err(format!(
                    "line {line}: expected sni <domain> <certificate.pem> <key.pem>"
                ));
            }
        }
        Ok(())
    }

    pub fn build(
        self,
        dir: &Path,
        previous: Option<&Listeners>,
        streams_only: bool,
    ) -> Result<Listeners, String> {
        if self.binds.is_empty() && !streams_only {
            return Err("missing listen directive".into());
        }
        let has_cert = self.has_cert();
        let implicit_tls = has_cert && !self.binds.iter().any(|(_, _, tls)| *tls == Some(true));
        let mut addresses = Vec::new();
        let mut seen = HashSet::new();
        for (line, addr, tls) in self.binds {
            let secure = tls.unwrap_or(implicit_tls);
            // Permit one ephemeral socket per protocol. A fixed socket
            // can only be used by a single protocol.
            if !seen.insert((addr, addr.port() == 0 && secure)) {
                return Err(format!("line {line}: duplicate listen address {addr}"));
            }
            if secure && !has_cert {
                return Err(format!(
                    "line {line}: https requires a tls or sni certificate"
                ));
            }
            addresses.push((addr, secure));
        }
        if has_cert && !addresses.iter().any(|(_, secure)| *secure) {
            return Err("tls or sni requires an HTTPS listener".into());
        }
        let mut certificates = tls::Certificates::default();
        for (name, files) in self.names {
            let cert = files.load(dir, Some(&name))?;
            certificates.by_name.insert(name, cert);
        }
        let mut automatic = HashMap::new();
        let mut managed = self.managed;
        match self.default {
            Some(DefaultCertificate::Files(files)) => {
                certificates.default = Some(files.load(dir, None)?)
            }
            Some(DefaultCertificate::Auto(settings)) => {
                if certificates.by_name.contains_key(&settings.domain)
                    || managed.contains_key(&settings.domain)
                {
                    return Err(format!("duplicate sni and ACME domain {}", settings.domain));
                }
                certificates.auto_default = Some(settings.domain.clone());
                managed.insert(settings.domain.clone(), settings);
            }
            None => {}
        }
        for (domain, settings) in managed {
            let old = previous.and_then(|l| l.automatic.get(&domain));
            let auto = acme::Automatic::prepare(settings, dir, old)?;
            certificates
                .auto
                .insert(domain.clone(), auto.resolver.clone());
            automatic.insert(domain, auto);
        }
        let tls = has_cert.then(|| tls::server(certificates)).transpose()?;
        Ok(Listeners {
            addresses,
            tls,
            automatic,
            bound: OnceLock::new(),
        })
    }
}
