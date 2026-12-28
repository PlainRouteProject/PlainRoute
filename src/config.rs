use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use pingora::http::RequestHeader;
use url::Url;

use crate::pool::{HealthCheck, Pool, Upstream};
use crate::static_files::Site;

#[derive(Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub workers: Option<usize>,
    pub tls: Option<Arc<rustls::ServerConfig>>,
    pub auto_reload: bool,
    pub shutdown_timeout: Duration,
    pub routes: Vec<Route>,
    pub pools: HashMap<String, Arc<Pool>>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
}

#[derive(Debug)]
pub struct Route {
    pub host: String,
    pub path_prefix: String,
    pub target: Target,
}

#[derive(Debug)]
pub enum Target {
    Proxy(Arc<Pool>),
    Static(Site),
}

impl Config {
    #[cfg(test)]
    fn parse(input: &str) -> Result<Self, String> {
        Self::load(input, Path::new("plainroute.conf"), None)
    }

    pub fn load(input: &str, path: &Path, previous: Option<&Self>) -> Result<Self, String> {
        let mut listen = None;
        let mut workers = None;
        let mut tls_files = None;
        let mut auto_reload = None;
        let mut shutdown_timeout = Duration::from_secs(30);
        let mut pools = HashMap::new();
        let mut pending = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_timeouts = HashSet::new();
        let mut connect_timeout = Duration::from_secs(5);
        let mut read_timeout = Duration::from_secs(30);
        let mut write_timeout = Duration::from_secs(30);

        let mut lines = input.lines().enumerate().filter_map(|(index, raw)| {
            let line = raw.split('#').next().unwrap_or("").trim();
            (!line.is_empty()).then_some((index + 1, line))
        });
        while let Some((line_number, line)) = lines.next() {
            let parts: Vec<_> = line.split_whitespace().collect();
            match parts.as_slice() {
                ["workers", args @ ..] => {
                    if workers.is_some() {
                        return Err(format!("line {line_number}: duplicate workers directive"));
                    }
                    workers =
                        Some(parse_workers(args).map_err(|e| format!("line {line_number}: {e}"))?);
                }
                ["tls", cert, key] => {
                    if tls_files.is_some() {
                        return Err(format!("line {line_number}: duplicate tls directive"));
                    }
                    tls_files = Some((line_number, *cert, *key));
                }
                ["tls", ..] => {
                    return Err(format!(
                        "line {line_number}: expected tls <certificate.pem> <key.pem>"
                    ));
                }
                ["reload", mode] => {
                    if auto_reload.is_some() {
                        return Err(format!("line {line_number}: duplicate reload directive"));
                    }
                    auto_reload = Some(match *mode {
                        "auto" => true,
                        "manual" => false,
                        _ => {
                            return Err(format!(
                                "line {line_number}: expected reload auto or reload manual"
                            ));
                        }
                    });
                }
                ["pool", name, "{"] => {
                    if !valid_pool_name(name) {
                        return Err(format!("line {line_number}: invalid pool name '{name}'"));
                    }
                    if pools.contains_key(*name) {
                        return Err(format!("line {line_number}: duplicate pool '{name}'"));
                    }
                    let pool = parse_pool(&mut lines, name, line_number)?;
                    let old = previous.and_then(|config| config.pools.get(*name));
                    pools.insert((*name).to_owned(), pool.reuse(old));
                }
                ["listen", address] => {
                    if listen.is_some() {
                        return Err(format!("line {line_number}: duplicate listen directive"));
                    }
                    let address = address.parse::<SocketAddr>().map_err(|_| {
                        format!("line {line_number}: listen must be an IP address and port")
                    })?;
                    listen = Some(address);
                }
                ["timeout", kind, value] => {
                    let timeout = match *kind {
                        "connect" => &mut connect_timeout,
                        "read" => &mut read_timeout,
                        "write" => &mut write_timeout,
                        "shutdown" => &mut shutdown_timeout,
                        _ => {
                            return Err(format!(
                                "line {line_number}: timeout must be connect, read, write, or shutdown"
                            ));
                        }
                    };
                    let duration = parse_duration(value, "timeout")
                        .map_err(|message| format!("line {line_number}: {message}"))?;
                    if !seen_timeouts.insert(*kind) {
                        return Err(format!("line {line_number}: duplicate {kind} timeout"));
                    }
                    *timeout = duration;
                }
                ["route", host, path_prefix, "->", target @ ..] => {
                    validate_host(host)
                        .map_err(|message| format!("line {line_number}: {message}"))?;
                    if !path_prefix.starts_with('/') {
                        return Err(format!("line {line_number}: route path must start with /"));
                    }
                    let key = (host.to_ascii_lowercase(), *path_prefix);
                    if !seen.insert(key) {
                        return Err(format!("line {line_number}: duplicate route"));
                    }
                    pending.push((line_number, *host, *path_prefix, target.to_vec()));
                }
                _ => {
                    return Err(format!(
                        "line {line_number}: expected listen, workers, tls, reload, timeout, pool, or route directive"
                    ));
                }
            }
        }

        let listen = listen.ok_or("missing listen directive")?;
        let workers = workers.flatten();
        if previous.is_some_and(|old| old.workers != workers) {
            return Err("changing workers requires a restart".to_owned());
        }
        if pending.is_empty() {
            return Err("at least one route is required".to_owned());
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        let mut routes = Vec::with_capacity(pending.len());
        for (line, host, path, target) in pending {
            let target = parse_target(&target, dir, &pools)
                .map_err(|message| format!("line {line}: {message}"))?;
            routes.push(Route {
                host: host.to_ascii_lowercase(),
                path_prefix: path.to_owned(),
                target,
            });
        }
        let tls = if let Some((line, cert, key)) = tls_files {
            Some(
                crate::tls::load(&dir.join(cert), &dir.join(key))
                    .map_err(|error| format!("line {line}: TLS {error}"))?,
            )
        } else {
            None
        };
        Ok(Self {
            listen,
            workers,
            tls,
            auto_reload: auto_reload.unwrap_or(false),
            shutdown_timeout,
            routes,
            pools,
            connect_timeout,
            read_timeout,
            write_timeout,
        })
    }

    pub fn find_route(&self, host: &str, path: &str) -> Option<usize> {
        let host = host.split(':').next().unwrap_or(host);
        self.routes
            .iter()
            .enumerate()
            .filter(|(_, route)| {
                (route.host == "*" || route.host.eq_ignore_ascii_case(host))
                    && path_matches(&route.path_prefix, path)
            })
            .max_by_key(|(_, route)| (route.host != "*", route.path_prefix.len()))
            .map(|(index, _)| index)
    }
}

fn parse_target(
    args: &[&str],
    dir: &Path,
    pools: &HashMap<String, Arc<Pool>>,
) -> Result<Target, String> {
    match args {
        ["static", root] | ["static", root, "spa"] => {
            Site::open(&dir.join(root), args.len() == 3).map(Target::Static)
        }
        // A single name can still refer to a pre-existing pool called "static".
        [name] if pools.contains_key(*name) => Ok(Target::Proxy(Arc::clone(&pools[*name]))),
        ["static", ..] => Err("expected static <directory> [spa]".to_owned()),
        [name] if valid_pool_name(name) => Err(format!("unknown pool '{name}'")),
        [url] => Ok(Target::Proxy(Arc::new(Pool::new(
            vec![parse_upstream(url)?],
            None,
        )))),
        _ => Err("expected a pool, http:// upstream, or static <directory> [spa]".to_owned()),
    }
}

fn parse_workers(args: &[&str]) -> Result<Option<usize>, &'static str> {
    let count = match args {
        ["auto"] => return Ok(None),
        [value] => value.parse::<usize>().ok(),
        _ => None,
    };
    match count {
        Some(n @ 1..=256) => Ok(Some(n)),
        _ => Err("expected workers auto or a number from 1 to 256"),
    }
}

fn valid_pool_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn parse_pool<'a>(
    lines: &mut impl Iterator<Item = (usize, &'a str)>,
    name: &str,
    start: usize,
) -> Result<Pool, String> {
    let mut servers = Vec::new();
    let mut health = None;
    for (number, line) in lines {
        let parts: Vec<_> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["server", url] => {
                let server = parse_upstream(url).map_err(|err| format!("line {number}: {err}"))?;
                if servers.contains(&server) {
                    return Err(format!("line {number}: duplicate server in pool '{name}'"));
                }
                servers.push(server);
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
                if servers.is_empty() {
                    return Err(format!(
                        "line {start}: pool '{name}' needs at least one server"
                    ));
                }
                return Ok(Pool::new(servers, health));
            }
            _ => {
                return Err(format!(
                    "line {number}: expected server, health, or }} in pool '{name}'"
                ));
            }
        }
    }
    Err(format!("line {start}: unclosed pool '{name}'"))
}

fn parse_health(path: &str, options: &[&str]) -> Result<HealthCheck, String> {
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

fn parse_duration(value: &str, field: &str) -> Result<Duration, String> {
    let invalid = || format!("{field} must be a positive duration such as 500ms or 5s");
    let (amount, millis) = if let Some(amount) = value.strip_suffix("ms") {
        (amount, true)
    } else if let Some(amount) = value.strip_suffix('s') {
        (amount, false)
    } else {
        return Err(invalid());
    };
    let amount = amount.parse::<u64>().map_err(|_| invalid())?;
    if amount == 0 {
        return Err(invalid());
    }
    Ok(if millis {
        Duration::from_millis(amount)
    } else {
        Duration::from_secs(amount)
    })
}

fn validate_host(host: &str) -> Result<(), &'static str> {
    if host == "*" {
        return Ok(());
    }
    if host.is_empty()
        || host.starts_with('-')
        || host.ends_with('-')
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
    {
        return Err("route host must be a hostname or *");
    }
    Ok(())
}

fn path_matches(prefix: &str, path: &str) -> bool {
    prefix == "/"
        || path == prefix
        || (path.starts_with(prefix)
            && (prefix.ends_with('/') || path.as_bytes().get(prefix.len()) == Some(&b'/')))
}

fn parse_upstream(value: &str) -> Result<Upstream, String> {
    let url = Url::parse(value).map_err(|error| format!("invalid upstream URL: {error}"))?;
    if url.scheme() != "http" {
        return Err("only http:// upstreams are supported for now".to_owned());
    }
    if !url.username().is_empty()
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
        .ok_or("upstream URL is missing a port")?;
    let address = url
        .socket_addrs(|| None)
        .map_err(|error| format!("cannot resolve upstream {host}: {error}"))?
        .into_iter()
        .next()
        .ok_or_else(|| format!("cannot resolve upstream {host}"))?;
    let host_header = match url.port() {
        Some(_) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    Ok(Upstream {
        addr: address,
        host: host_header,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_named_pools_before_or_after_routes() {
        let config = Config::parse(
            "listen 127.0.0.1:8080
             route example.test /api -> app
             pool app {
                 server http://127.0.0.1:3001
                 server http://127.0.0.1:3002
                 health /ready every 5s timeout 500ms
             }
             route * / -> app
             route example.test /assets -> http://127.0.0.1:3003",
        )
        .unwrap();
        assert_eq!(config.find_route("example.test", "/api/items"), Some(0));
        assert_eq!(config.find_route("example.test", "/assets"), Some(2));
    }

    #[test]
    fn health_check_defaults_and_invalid_interval() {
        let check = parse_health("/health", &[]).unwrap();
        assert_eq!(check.every, Duration::from_secs(5));
        assert_eq!(check.timeout, Duration::from_secs(2));

        let err = parse_health("/health", &["every", "0s", "timeout", "2s"]).unwrap_err();
        assert!(err.contains("interval"), "{err}");
    }

    #[test]
    fn rejects_invalid_pool_configuration_with_line_numbers() {
        let base = "listen 127.0.0.1:8080\nroute * / -> api\n";
        let start = "pool api {\nserver http://127.0.0.1:3001\n";
        for (pool, line, reason) in [
            ("", 2, "unknown pool"),
            ("pool api {\n}", 3, "at least one server"),
            (start, 3, "unclosed pool"),
            ("pool bad/name {", 3, "pool name"),
            ("pool api {\nserver https://example.test\n}", 4, "http://"),
            (
                "pool api {\nserver http://127.0.0.1:3001\n}\npool api {",
                6,
                "duplicate pool",
            ),
        ] {
            let err = Config::parse(&format!("{base}{pool}")).unwrap_err();
            assert!(
                err.starts_with(&format!("line {line}:")) && err.contains(reason),
                "{err}"
            );
        }
        for directive in [
            "server http://127.0.0.1:3001",
            "health ready",
            "health /ok every 0s",
            "health /ok timeout 3",
            "health /ok every 1s every 2s",
            "health /ok typo 3s",
            "health /one\nhealth /two",
        ] {
            let err = Config::parse(&format!("{base}{start}{directive}\n}}")).unwrap_err();
            assert!(
                err.starts_with(if directive.contains('\n') {
                    "line 6:"
                } else {
                    "line 5:"
                }),
                "{err}"
            );
        }
    }

    #[test]
    fn selects_specific_host_and_longest_path() {
        let config = Config::parse(
            "listen 127.0.0.1:8080\n\
             route * / -> http://127.0.0.1:3000\n\
             route example.test /api -> http://127.0.0.1:3001\n\
             route example.test / -> http://127.0.0.1:3002\n",
        )
        .unwrap();

        assert_eq!(
            config.find_route("example.test:8080", "/api/users"),
            Some(1)
        );
        assert_eq!(config.find_route("example.test", "/apix"), Some(2));
        assert_eq!(config.find_route("other.test", "/api/users"), Some(0));
    }

    #[test]
    fn rejects_duplicate_routes_with_line_number() {
        let error = Config::parse(
            "listen 127.0.0.1:8080\n\
             route example.test / -> http://127.0.0.1:3000\n\
             route EXAMPLE.test / -> http://127.0.0.1:3001\n",
        )
        .unwrap_err();
        assert_eq!(error, "line 3: duplicate route");
    }

    #[test]
    fn workers_default_to_auto_and_accept_explicit_limits() {
        let base = "listen 127.0.0.1:8080\nroute * / -> http://127.0.0.1:3000\n";
        assert_eq!(Config::parse(base).unwrap().workers, None);
        assert_eq!(
            Config::parse(&format!("{base}workers auto"))
                .unwrap()
                .workers,
            None
        );
        for n in [1, 8, 256] {
            let conf = Config::parse(&format!("{base}workers {n}")).unwrap();
            assert_eq!(conf.workers, Some(n));
        }
        for bad in [
            "workers",
            "workers auto 2",
            "workers -1",
            "workers 0",
            "workers 257",
        ] {
            let err = Config::parse(&format!("{base}{bad}")).unwrap_err();
            assert!(err.starts_with("line 3: expected workers"), "{err}");
        }
    }

    #[test]
    fn reload_is_opt_in_and_shutdown_is_bounded() {
        let base = "listen 127.0.0.1:8080\nroute * / -> http://127.0.0.1:3000\n";
        let defaults = Config::parse(base).unwrap();
        assert!(!defaults.auto_reload);
        assert_eq!(defaults.shutdown_timeout, Duration::from_secs(30));
        let custom = Config::parse(&format!("{base}reload auto\ntimeout shutdown 500ms")).unwrap();
        assert!(custom.auto_reload);
        assert_eq!(custom.shutdown_timeout, Duration::from_millis(500));
        for bad in [
            "reload yes",
            "reload manual\nreload auto",
            "timeout shutdown 0s",
            "timeout shutdown 1s\ntimeout shutdown 2s",
        ] {
            assert!(Config::parse(&format!("{base}{bad}")).is_err());
        }
    }

    #[test]
    fn parses_timeouts_and_rejects_invalid_values() {
        let base = "listen 127.0.0.1:8080\nroute * / -> http://127.0.0.1:3000\n";
        let defaults = Config::parse(base).unwrap();
        assert_eq!(defaults.connect_timeout, Duration::from_secs(5));
        assert_eq!(defaults.read_timeout, Duration::from_secs(30));
        assert_eq!(defaults.write_timeout, Duration::from_secs(30));

        let custom = Config::parse(&format!(
            "{base}timeout connect 250ms\ntimeout read 2s\ntimeout write 3s\n"
        ))
        .unwrap();
        assert_eq!(custom.connect_timeout, Duration::from_millis(250));
        assert_eq!(custom.read_timeout, Duration::from_secs(2));
        assert_eq!(custom.write_timeout, Duration::from_secs(3));

        let invalid = Config::parse(&format!("{base}timeout read 0s\n")).unwrap_err();
        assert!(invalid.contains("line 3: timeout must be a positive duration"));
        let duplicate =
            Config::parse(&format!("{base}timeout read 1s\ntimeout read 2s\n")).unwrap_err();
        assert_eq!(duplicate, "line 4: duplicate read timeout");
        let unknown = Config::parse(&format!("{base}timeout idle 1s\n")).unwrap_err();
        assert_eq!(
            unknown,
            "line 3: timeout must be connect, read, write, or shutdown"
        );
    }
}
