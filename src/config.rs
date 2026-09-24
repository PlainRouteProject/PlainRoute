use std::collections::HashSet;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

use url::Url;

#[derive(Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub routes: Vec<Route>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
}

#[derive(Debug)]
pub struct Route {
    pub host: String,
    pub path_prefix: String,
    pub upstream_addr: SocketAddr,
    pub upstream_host: String,
}

impl Config {
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut listen = None;
        let mut routes = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_timeouts = HashSet::new();
        let mut connect_timeout = Duration::from_secs(5);
        let mut read_timeout = Duration::from_secs(30);
        let mut write_timeout = Duration::from_secs(30);

        for (index, raw_line) in input.lines().enumerate() {
            let line_number = index + 1;
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }

            let parts: Vec<_> = line.split_whitespace().collect();
            match parts.as_slice() {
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
                        _ => {
                            return Err(format!(
                                "line {line_number}: timeout must be connect, read, or write"
                            ));
                        }
                    };
                    let duration = parse_duration(value)
                        .map_err(|message| format!("line {line_number}: {message}"))?;
                    if !seen_timeouts.insert(*kind) {
                        return Err(format!("line {line_number}: duplicate {kind} timeout"));
                    }
                    *timeout = duration;
                }
                ["route", host, path_prefix, "->", upstream] => {
                    validate_host(host)
                        .map_err(|message| format!("line {line_number}: {message}"))?;
                    if !path_prefix.starts_with('/') {
                        return Err(format!("line {line_number}: route path must start with /"));
                    }
                    let key = (host.to_ascii_lowercase(), *path_prefix);
                    if !seen.insert(key) {
                        return Err(format!("line {line_number}: duplicate route"));
                    }
                    let (upstream_addr, upstream_host) = parse_upstream(upstream)
                        .map_err(|message| format!("line {line_number}: {message}"))?;
                    routes.push(Route {
                        host: host.to_ascii_lowercase(),
                        path_prefix: (*path_prefix).to_owned(),
                        upstream_addr,
                        upstream_host,
                    });
                }
                _ => {
                    return Err(format!(
                        "line {line_number}: expected listen, timeout, or route directive"
                    ));
                }
            }
        }

        let listen = listen.ok_or("missing listen directive")?;
        if routes.is_empty() {
            return Err("at least one route is required".to_owned());
        }
        Ok(Self {
            listen,
            routes,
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

fn parse_duration(value: &str) -> Result<Duration, &'static str> {
    let invalid = "timeout must be a positive duration such as 500ms or 5s";
    let (amount, millis) = if let Some(amount) = value.strip_suffix("ms") {
        (amount, true)
    } else if let Some(amount) = value.strip_suffix('s') {
        (amount, false)
    } else {
        return Err(invalid);
    };
    let amount = amount.parse::<u64>().map_err(|_| invalid)?;
    if amount == 0 {
        return Err(invalid);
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

fn parse_upstream(value: &str) -> Result<(SocketAddr, String), String> {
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
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve upstream {host}: {error}"))?
        .next()
        .ok_or_else(|| format!("cannot resolve upstream {host}"))?;
    let host_header = match url.port() {
        Some(_) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    Ok((address, host_header))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(unknown, "line 3: timeout must be connect, read, or write");
    }
}
