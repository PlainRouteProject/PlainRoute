use std::collections::HashSet;
use std::net::{SocketAddr, ToSocketAddrs};

use url::Url;

#[derive(Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub routes: Vec<Route>,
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
                        "line {line_number}: expected listen or route directive"
                    ));
                }
            }
        }

        let listen = listen.ok_or("missing listen directive")?;
        if routes.is_empty() {
            return Err("at least one route is required".to_owned());
        }
        Ok(Self { listen, routes })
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
}
