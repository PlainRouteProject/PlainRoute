use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use pingora::http::RequestHeader;
use pingora::utils::tls::WrappedX509;
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use url::Url;
use x509_parser::prelude::{FromDer, X509Certificate};

use super::parse_duration;
use crate::pool::{Balance, HealthCheck, Pool, Upstream};
use crate::resilience::{Policy, Threshold};

pub(super) fn parse_pool<'a>(
    lines: &mut impl Iterator<Item = (usize, &'a str)>,
    name: &str,
    start: usize,
    dir: &Path,
) -> Result<Pool, String> {
    let mut servers: Vec<Upstream> = Vec::new();
    let mut discovery = None;
    let mut health = None;
    let mut balance = None;
    let mut retries = None;
    let mut policy = Policy::default();
    for (number, line) in lines {
        let parts: Vec<_> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["discover", kind @ ("dns" | "docker"), url, options @ ..] if discovery.is_none() => {
                let (every, options) = match options {
                    ["every", value, rest @ ..] => {
                        (resilience_duration(number, "dns_refresh", value)?, rest)
                    }
                    _ => (Duration::from_secs(5), options),
                };
                let template = parse_peer(url, options, dir, Member::Discovered)
                    .map_err(|err| format!("line {number}: {err}"))?;
                discovery = Some((template, every, *kind == "docker"));
            }
            ["server", url, options @ ..] => {
                let server = parse_peer(url, options, dir, Member::Static)
                    .map_err(|err| format!("line {number}: {err}"))?;
                if servers
                    .iter()
                    .any(|existing| existing.same_endpoint(&server))
                {
                    return Err(format!("line {number}: duplicate server in pool '{name}'"));
                }
                servers.push(server);
            }
            ["balance", mode] if balance.is_none() => {
                balance = Some(match *mode {
                    "least_connections" => Balance::Least,
                    "round_robin" => Balance::RoundRobin,
                    _ => {
                        return Err(format!(
                            "line {number}: expected balance round_robin or balance least_connections"
                        ));
                    }
                });
            }
            ["balance", ..] => {
                return Err(format!("line {number}: expected one balance directive"));
            }
            ["retry", count] if retries.is_none() => {
                retries = Some(
                    count
                        .parse::<u8>()
                        .ok()
                        .filter(|n| *n <= 15)
                        .ok_or_else(|| format!("line {number}: expected retry 0 to 15"))?,
                );
            }
            ["circuit_breaker", count, "cooldown", value] if policy.breaker.is_none() => {
                let failures = count
                    .parse::<u16>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        format!("line {number}: expected a positive circuit_breaker threshold")
                    })?;
                let cooldown = resilience_duration(number, "cooldown", value)?;
                policy.breaker = Some(Threshold { failures, cooldown });
            }
            ["dns_refresh", value] if policy.dns_refresh.is_none() => {
                policy.dns_refresh = Some(resilience_duration(number, "dns_refresh", value)?);
            }
            ["retry" | "circuit_breaker" | "dns_refresh", ..] => {
                return Err(format!(
                    "line {number}: duplicate or malformed {} in pool '{name}'",
                    parts[0]
                ));
            }
            ["health", path, options @ ..] => {
                if health.is_some() {
                    return Err(format!(
                        "line {number}: duplicate health check in pool '{name}'"
                    ));
                }
                health = Some(
                    parse_health(path, options).map_err(|err| format!("line {number}: {err}"))?,
                );
            }
            ["}"] => {
                policy.retries = retries.unwrap_or(0);
                let balance = balance.unwrap_or(Balance::RoundRobin);
                if let Some((template, every, docker)) = discovery {
                    if !servers.is_empty() || policy.dns_refresh.is_some() {
                        return Err(format!(
                            "line {start}: discover replaces server and dns_refresh in pool '{name}'"
                        ));
                    }
                    return Ok(Pool::discovered(
                        template, every, docker, health, balance, policy,
                    ));
                }
                if servers.is_empty() {
                    return Err(format!(
                        "line {start}: pool '{name}' needs at least one server"
                    ));
                }
                return Ok(Pool::with_balance(servers, health, balance).with_policy(policy));
            }
            _ => {
                return Err(format!(
                    "line {number}: expected server, discover, health, balance, retry, circuit_breaker, dns_refresh, or }} in pool '{name}'"
                ));
            }
        }
    }
    Err(format!("line {start}: unclosed pool '{name}'"))
}

fn resilience_duration(line: usize, field: &str, value: &str) -> Result<Duration, String> {
    let d = parse_duration(value, field).map_err(|e| format!("line {line}: {e}"))?;
    if d > Duration::from_secs(86400) || (field == "dns_refresh" && d < Duration::from_millis(100))
    {
        return Err(format!("line {line}: {field} exceeds allowed range"));
    }
    Ok(d)
}

pub(super) fn parse_health(path: &str, options: &[&str]) -> Result<HealthCheck, String> {
    if !path.starts_with('/') || RequestHeader::build("GET", path.as_bytes(), None).is_err() {
        return Err("expected a health check path such as /health".to_owned());
    }
    let mut every = None;
    let mut timeout = None;
    for pair in options.chunks(2) {
        match pair {
            ["every", value] if every.is_none() => {
                every = Some(parse_duration(value, "health check interval (every)")?);
            }
            ["timeout", value] if timeout.is_none() => {
                timeout = Some(parse_duration(value, "health check timeout")?);
            }
            _ => return Err("expected health /path [every 5s] [timeout 2s]".to_owned()),
        }
    }
    Ok(HealthCheck {
        path: path.to_owned(),
        every: every.unwrap_or(Duration::from_secs(5)),
        timeout: timeout.unwrap_or(Duration::from_secs(2)),
    })
}

pub(super) fn parse_upstream(
    value: &str,
    options: &[&str],
    dir: &Path,
) -> Result<Upstream, String> {
    parse_peer(value, options, dir, Member::Direct)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Member {
    Direct,
    Static,
    Discovered,
}

fn parse_peer(
    value: &str,
    options: &[&str],
    dir: &Path,
    member: Member,
) -> Result<Upstream, String> {
    let url = Url::parse(value).map_err(|error| format!("invalid upstream URL: {error}"))?;
    let tls = match url.scheme() {
        "http" => false,
        "https" => true,
        _ => return Err("expected an http:// or https:// upstream".to_owned()),
    };
    // URL parsers can normalize away a path, extra slashes or an empty
    // authority. Reject those inputs instead of silently routing elsewhere.
    let (_, authority) = value
        .split_once("://")
        .ok_or("expected an http:// or https:// upstream")?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if authority.contains(['/', '\\', '@'])
        || authority.ends_with(':')
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err("upstream must contain only scheme, host, and optional port".to_owned());
    }
    let host = url.host_str().ok_or("upstream URL is missing a host")?;
    let port = url
        .port_or_known_default()
        .filter(|p| *p > 0)
        .ok_or("upstream port must be 1 to 65535")?;
    let mut weight = None;
    let mut h2 = false;
    let mut sni = None;
    let mut ca = None;
    let mut args = options.iter().copied();
    while let Some(key) = args.next() {
        match key {
            "weight" if member == Member::Static && weight.is_none() => {
                weight = Some(
                    args.next()
                        .and_then(|v| v.parse::<u16>().ok())
                        .filter(|n| *n > 0)
                        .ok_or("weight must be 1 to 65535")?,
                );
            }
            "weight" => return Err("weight is allowed once per pool server".to_owned()),
            "h2" if !h2 => h2 = true,
            "sni" | "ca" if !tls => return Err(format!("{key} requires an https:// upstream")),
            "sni" if sni.is_none() => sni = Some(args.next().ok_or("expected sni <name>")?),
            "ca" if ca.is_none() => {
                let file = args.next().ok_or("expected ca <file.pem>")?;
                ca = Some(
                    load_ca(&dir.join(file))
                        .map_err(|e| format!("cannot load upstream CA '{file}': {e}"))?,
                );
            }
            _ => return Err("expected upstream options [h2] [ca file.pem] [sni name]".to_owned()),
        }
    }
    let server_name = if tls {
        let name = sni.unwrap_or_else(|| host.trim_matches(['[', ']']));
        if name.contains('_') || ServerName::try_from(name).is_err() {
            return Err("invalid upstream TLS server name".to_owned());
        }
        Some(name.to_owned())
    } else {
        None
    };
    let address = if member == Member::Discovered {
        // Only the port is used until the first successful background lookup.
        // Discovery may start before container names are registered.
        if !matches!(url.host(), Some(url::Host::Domain(_)))
            || host.parse::<http::uri::Authority>().is_err()
        {
            return Err("discover requires a DNS name".into());
        }
        std::net::SocketAddr::from(([0, 0, 0, 0], port))
    } else {
        url.socket_addrs(|| None)
            .map_err(|error| format!("cannot resolve upstream {host}: {error}"))?
            .into_iter()
            .next()
            .ok_or_else(|| format!("cannot resolve upstream {host}"))?
    };
    let host_header = match url.port() {
        Some(_) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    Upstream::new(
        address,
        host_header,
        server_name,
        ca,
        h2,
        weight.unwrap_or(1),
    )
}

fn load_ca(path: &Path) -> Result<Arc<[WrappedX509]>, String> {
    let mut store = rustls::RootCertStore::empty();
    let mut result = Vec::new();
    for cert in CertificateDer::pem_file_iter(path).map_err(|e| e.to_string())? {
        let cert = cert.map_err(|_| "invalid certificate PEM")?;
        store
            .add(cert.clone())
            .map_err(|_| "invalid CA certificate")?;
        let parsed = WrappedX509::try_new(cert.as_ref().to_vec(), |der| {
            X509Certificate::from_der(der)
                .map(|(_, cert)| cert)
                .map_err(|_| "invalid X.509 certificate")
        })?;
        result.push(parsed);
    }
    if result.is_empty() {
        return Err("no PEM certificates".to_owned());
    }
    Ok(result.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_upstream_protocol_and_tls_options() {
        let dir = Path::new(".");
        for (url, options) in [
            ("http://127.0.0.1", "weight 2"),
            ("http://127.0.0.1", "ca cert.pem"),
            ("http://127.0.0.1", "sni api.test"),
            ("https://127.0.0.1", "sni"),
            ("https://127.0.0.1", "ca"),
            ("https://127.0.0.1", "h2 h2"),
            ("https://127.0.0.1", "sni invalid_host"),
            ("https://127.0.0.1", "sni a.test sni b.test"),
            ("https://127.0.0.1", "insecure"),
            ("https://user:pass@127.0.0.1", ""),
            ("https://127.0.0.1/path", ""),
            ("https://127.0.0.1?q=1", ""),
            ("https://127.0.0.1:0", ""),
            ("https:127.0.0.1", ""),
        ] {
            let args = options.split_whitespace().collect::<Vec<_>>();
            assert!(parse_upstream(url, &args, dir).is_err(), "{url} {options}");
        }
        let peer = parse_upstream("https://[::1]", &["h2"], dir).unwrap();
        assert_eq!(peer.host, "[::1]");
        assert_eq!(peer.addr.port(), 443);
        assert_eq!(peer.peer().sni, "::1");
    }

    #[test]
    fn rejects_invalid_weights_and_multiple_balance_directives() {
        for directive in [
            "server http://127.0.0.1 weight 0",
            "server http://127.0.0.1 weight 65536",
            "server http://127.0.0.1 weight",
            "server http://127.0.0.1 weight 1 weight 2",
            "server http://127.0.0.1 weight 1\nserver http://127.0.0.1 weight 2",
            "balance round_robin\nbalance least_connections",
            "balance random",
        ] {
            let text = format!("{directive}\nserver http://127.0.0.1:8081\n}}");
            let mut lines = text.lines().enumerate();
            let error = parse_pool(&mut lines, "app", 1, Path::new(".")).unwrap_err();
            assert!(error.starts_with("line "), "{directive}: {error}");
        }
    }
}
