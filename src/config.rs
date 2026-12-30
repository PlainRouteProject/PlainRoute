use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

mod matcher;
mod sites;
mod upstreams;
use crate::pool::Pool;
use crate::static_files::Site;
pub use sites::Site as VirtualHost;
#[cfg(test)]
use upstreams::parse_health;
use upstreams::{parse_pool, parse_upstream};

#[derive(Debug)]
pub struct Config {
    pub listeners: crate::listeners::Listeners,
    pub http3: bool,
    pub admin: Option<crate::admin::Settings>,
    pub generation: u64,
    pub streams: crate::stream::Streams,
    pub policy: crate::policy::Policy,
    pub rules: Vec<crate::rules::Rule>,
    pub metrics: Arc<crate::metrics::Metrics>,
    pub logging: crate::access_log::Settings,
    pub idle_pool: usize,
    pub health_path: Option<String>,
    pub ready_path: Option<String>,
    pub metrics_path: Option<String>,
    pub content: crate::content::Content,
    pub workers: Option<usize>,
    pub auto_reload: bool,
    pub shutdown_timeout: Duration,
    pub routes: Vec<Route>,
    by_host: HashMap<String, Vec<usize>>,
    pub sites: HashMap<String, Arc<VirtualHost>>,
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
    pub conditions: Option<Arc<matcher::Conditions>>,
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
        let mut listeners = crate::listeners::Builder::default();
        let mut sites = HashMap::new();
        let mut site_settings = Vec::new();
        let mut certificates = Vec::new();
        let mut contact = None;
        let mut http3 = None;
        let mut admin = None;
        let mut streams = crate::stream::Streams::default();
        let mut policy = crate::policy::Policy::default();
        let mut rules = Vec::new();
        let mut logging = crate::access_log::Settings::default();
        let mut idle_pool = None;
        let mut health_path = None;
        let mut ready_path = None;
        let mut metrics_path = None;
        let mut content = crate::content::Content::default();
        let dir = path.parent().unwrap_or(Path::new("."));
        let mut workers = None;
        let mut auto_reload = None;
        let mut shutdown_timeout = Duration::from_secs(30);
        let mut pools = HashMap::new();
        let mut pending = Vec::new();
        let mut route_hosts = HashSet::new();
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
                ["admin", addr, "token_file", file] if admin.is_none() => {
                    admin = Some(
                        crate::admin::Settings::load(addr, &dir.join(file))
                            .map_err(|e| format!("line {line_number}: {e}"))?,
                    );
                }
                ["admin", ..] => {
                    return Err(format!(
                        "line {line_number}: expected one admin <loopback:port> token_file <file>"
                    ));
                }
                ["tcp" | "udp", addr, "{"] => {
                    streams.parse(parts[0], addr, line_number, &mut lines)?
                }
                ["acme_email", email] if contact.is_none() => {
                    crate::listeners::validate_email(email, line_number)?;
                    contact = Some(*email);
                }
                ["site", names @ .., "{"] => {
                    let mut block = sites::parse(names, line_number, &mut lines, dir)?;
                    if block
                        .routes
                        .len()
                        .saturating_mul(block.names.len())
                        .saturating_add(pending.len())
                        > 100_000
                    {
                        return Err(format!("line {line_number}: too many expanded routes"));
                    }
                    block.site.name = block.names[0].to_ascii_lowercase();
                    block.site.policy.inherit(
                        previous
                            .and_then(|c| c.sites.get(&block.site.name))
                            .map(|s| &s.policy),
                    );
                    let settings = site_settings.len();
                    site_settings.push((line_number, block.site));
                    for name in block.names {
                        let key = name.to_ascii_lowercase();
                        if sites.insert(key.clone(), settings).is_some()
                            || route_hosts.contains(&key)
                        {
                            return Err(format!(
                                "line {line_number}: duplicate site or conflicting route for {name}"
                            ));
                        }
                        if let Some((line, args)) = &block.https {
                            certificates.push((*line, name, args.clone()));
                        }
                        for (line, path, target, conditions) in &block.routes {
                            if !conditions
                                .as_ref()
                                .is_some_and(|c| c.conditional() || c.regex())
                                && !seen.insert((key.clone(), *path))
                            {
                                return Err(format!("line {line}: duplicate route"));
                            }
                            pending.push((*line, name, *path, target.clone(), conditions.clone()));
                        }
                    }
                }
                ["workers", args @ ..] => {
                    if workers.is_some() {
                        return Err(format!("line {line_number}: duplicate workers directive"));
                    }
                    workers =
                        Some(parse_workers(args).map_err(|e| format!("line {line_number}: {e}"))?);
                }
                ["listen" | "tls" | "sni", ..] => listeners.parse(line_number, &parts)?,
                ["http3", mode @ ("on" | "off")] if http3.is_none() => http3 = Some(*mode == "on"),
                ["http3", ..] => {
                    return Err(format!(
                        "line {line_number}: expected one http3 on or http3 off directive"
                    ));
                }
                ["compress" | "cache" | "cache_disk" | "cache_stale", ..] => content
                    .configure(&parts)
                    .map_err(|e| format!("line {line_number}: {e}"))?,
                ["upstream_idle", n] if idle_pool.is_none() => {
                    idle_pool = Some(
                        n.parse::<usize>()
                            .ok()
                            .filter(|n| (1..=65536).contains(n))
                            .ok_or_else(|| {
                                format!("line {line_number}: expected upstream_idle 1..65536")
                            })?,
                    );
                }
                [
                    "access_log" | "error_log" | "log_format" | "log_rotate" | "request_id",
                    ..,
                ] => logging
                    .parse(&parts, dir)
                    .map_err(|e| format!("line {line_number}: {e}"))?,
                ["health" | "ready", p] if p.starts_with('/') && !p.contains(['?', '#']) => {
                    let slot = if parts[0] == "health" {
                        &mut health_path
                    } else {
                        &mut ready_path
                    };
                    if slot.replace((*p).to_owned()).is_some() {
                        return Err(format!(
                            "line {line_number}: duplicate {} directive",
                            parts[0]
                        ));
                    }
                }
                ["timeout", "header" | "keepalive", ..]
                | [
                    "trusted_proxy" | "real_ip" | "allow" | "block" | "limit",
                    ..,
                ] => policy
                    .parse(&parts)
                    .map_err(|e| format!("line {line_number}: {e}"))?,
                ["rewrite" | "redirect", ..] => rules.push(
                    crate::rules::Rule::parse(&parts)
                        .map_err(|e| format!("line {line_number}: {e}"))?,
                ),
                ["metrics", p]
                    if metrics_path.is_none() && p.starts_with('/') && !p.contains(['?', '#']) =>
                {
                    metrics_path = Some((*p).to_owned())
                }
                ["metrics", ..] => {
                    return Err(format!(
                        "line {line_number}: expected one metrics /path directive"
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
                    let pool = parse_pool(&mut lines, name, line_number, dir)?;
                    let old = previous.and_then(|config| config.pools.get(*name));
                    pools.insert((*name).to_owned(), pool.reuse(old));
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
                    if !path_prefix.starts_with('/') || path_prefix.contains('?') {
                        return Err(format!(
                            "line {line_number}: expected a /path without a query"
                        ));
                    }
                    let name = host.to_ascii_lowercase();
                    route_hosts.insert(name.clone());
                    if sites.contains_key(&name) {
                        return Err(format!(
                            "line {line_number}: put routes for {host} inside its site"
                        ));
                    }
                    let key = (name, *path_prefix);
                    if !seen.insert(key) {
                        return Err(format!("line {line_number}: duplicate route"));
                    }
                    pending.push((line_number, *host, *path_prefix, target.to_vec(), None));
                }
                _ => {
                    return Err(format!(
                        "line {line_number}: unknown or malformed directive '{0}'",
                        parts[0]
                    ));
                }
            }
        }

        for (line, name, args) in certificates {
            listeners.site_certificate(line, name, &args, contact)?;
        }
        if !sites.is_empty() {
            listeners.site_defaults();
        }
        let listeners = listeners.build(
            dir,
            previous.map(|c| &c.listeners),
            pending.is_empty() && !streams.is_empty(),
        )?;
        let http3 = http3.unwrap_or(false);
        if http3 && listeners.tls.is_none() {
            return Err("http3 on requires an HTTPS listener".into());
        }
        streams.validate(&listeners.addresses, http3)?;
        if let Some(settings) = &admin {
            streams
                .validate(&[(settings.addr, false)], false)
                .map_err(|_| "admin conflicts with a TCP listener")?;
        }
        if previous
            .is_some_and(|c| c.admin.as_ref().map(|a| a.addr) != admin.as_ref().map(|a| a.addr))
        {
            return Err("changing the admin listener requires a restart".into());
        }
        if let Some(settings) = &admin
            && settings.addr.port() != 0
            && listeners.addresses.iter().any(|(a, _)| {
                a.port() == settings.addr.port()
                    && (a.ip() == settings.addr.ip()
                        || (a.ip().is_unspecified() && a.is_ipv4() == settings.addr.is_ipv4()))
            })
        {
            return Err("admin requires a dedicated listener".into());
        }
        let idle_pool = idle_pool.unwrap_or(128);
        if previous.is_some_and(|c| c.idle_pool != idle_pool) {
            return Err("changing upstream_idle requires a restart".into());
        }
        let mut endpoints = HashSet::new();
        for path in [&metrics_path, &health_path, &ready_path]
            .into_iter()
            .flatten()
        {
            if !endpoints.insert(path) {
                return Err(format!(
                    "metrics, health and ready paths must be distinct: {path}"
                ));
            }
        }
        logging.validate(site_settings.iter().map(|(_, site)| &site.logs))?;
        policy.validate()?;
        policy.inherit(previous.map(|c| &c.policy));
        crate::rules::validate(&rules)?;
        let mut shared = Vec::with_capacity(site_settings.len());
        for (line, mut site) in site_settings {
            crate::rules::inherit(&mut site.rules, &rules)
                .map_err(|e| format!("line {line}: {e}"))?;
            if metrics_path.is_some() {
                site.metrics = Some(
                    previous
                        .and_then(|old| old.sites.get(&site.name))
                        .filter(|prev| prev.name == site.name)
                        .and_then(|prev| prev.metrics.clone())
                        .unwrap_or_default(),
                );
            }
            shared.push(Arc::new(site));
        }
        let sites = sites
            .into_iter()
            .map(|(name, index)| (name, shared[index].clone()))
            .collect();
        let metrics = previous.map(|c| c.metrics.clone()).unwrap_or_default();
        let workers = workers.flatten();
        if previous.is_some_and(|old| old.workers != workers) {
            return Err("changing workers requires a restart".to_owned());
        }
        if pending.is_empty() && (streams.is_empty() || !listeners.addresses.is_empty()) {
            return Err("at least one route is required".to_owned());
        }
        let mut routes = Vec::with_capacity(pending.len());
        for (line, host, path, target, conditions) in pending {
            let target = parse_target(&target, dir, &pools)
                .map_err(|message| format!("line {line}: {message}"))?;
            if conditions.as_ref().is_some_and(|c| c.ttl.is_some())
                && matches!(target, Target::Static(_))
            {
                return Err(format!("line {line}: route cache requires a proxy"));
            }
            routes.push(Route {
                conditions,
                host: host.to_ascii_lowercase(),
                path_prefix: path.to_owned(),
                target,
            });
        }
        if routes.iter().any(|r| {
            r.conditions
                .as_ref()
                .and_then(|c| c.ttl)
                .is_some_and(|t| !t.is_zero())
        }) {
            content.enable_routes();
        }
        content.validate(dir, input)?;
        // Index once per generation. Within a host the first matching prefix
        // is the longest. Preserve the stable route indices used by reloads.
        let mut by_host = HashMap::<String, Vec<usize>>::new();
        for (index, route) in routes.iter().enumerate() {
            by_host.entry(route.host.clone()).or_default().push(index);
        }
        for group in by_host.values_mut() {
            // Prefer longest explicit prefixes, then regexes in file order,
            // then the root fallback. More specific predicates precede defaults.
            group.sort_by_key(|&i| {
                let r = &routes[i];
                let rule = r.conditions.as_ref();
                (
                    std::cmp::Reverse(r.path_prefix.len()),
                    !rule.is_some_and(|c| c.regex()),
                    !rule.is_some_and(|c| c.conditional() && !c.regex()),
                )
            });
        }
        Ok(Self {
            by_host,
            streams,
            admin,
            generation: previous.map_or(1, |old| old.generation + 1),
            listeners,
            sites,
            workers,
            http3,
            policy,
            rules,
            metrics,
            metrics_path,
            logging,
            idle_pool,
            health_path,
            ready_path,
            content,
            auto_reload: auto_reload.unwrap_or(false),
            shutdown_timeout,
            routes,
            pools,
            connect_timeout,
            read_timeout,
            write_timeout,
        })
    }

    pub fn site(&self, host: &str) -> Option<(&str, &Arc<VirtualHost>)> {
        if self.sites.is_empty() {
            return None;
        }
        let lower;
        let key = if host.bytes().any(|b| b.is_ascii_uppercase()) {
            lower = host.to_ascii_lowercase();
            lower.as_str()
        } else {
            host
        };
        let entry = self.sites.get_key_value(key).or_else(|| {
            if key != "*" && self.by_host.contains_key(key) {
                None
            } else {
                self.sites.get_key_value("*")
            }
        })?;
        Some((entry.0, entry.1))
    }

    pub fn open_logs(&self) -> Result<(), String> {
        self.logging.logs.open()?;
        for (name, site) in &self.sites {
            if name == &site.name {
                site.logs.open()?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn find_route(&self, host: &str, path: &str) -> Option<usize> {
        self.select_route(host, path, None)
    }

    pub fn select_route(
        &self,
        host: &str,
        path: &str,
        request: Option<&pingora::http::RequestHeader>,
    ) -> Option<usize> {
        let matches = |route: &Route| {
            path_matches(&route.path_prefix, path)
                && route
                    .conditions
                    .as_ref()
                    .is_none_or(|c| c.matches(path, request))
        };
        let host = host.split(':').next().unwrap_or(host);
        if let [route] = self.routes.as_slice() {
            return ((route.host == "*" || route.host.eq_ignore_ascii_case(host))
                && matches(route))
            .then_some(0);
        }
        let lower;
        let key = if host.bytes().any(|b| b.is_ascii_uppercase()) {
            lower = host.to_ascii_lowercase();
            lower.as_str()
        } else {
            host
        };
        let find = |name: &str| {
            self.by_host
                .get(name)?
                .iter()
                .copied()
                .find(|&i| matches(&self.routes[i]))
        };
        // A selected site owns its entire namespace. Wildcard legacy routes
        // remain available only to legacy hosts.
        find(key).or_else(|| {
            if key == "*" || self.sites.contains_key(key) || self.sites.contains_key("*") {
                None
            } else {
                find("*")
            }
        })
    }
}

fn parse_target(
    args: &[&str],
    dir: &Path,
    pools: &HashMap<String, Arc<Pool>>,
) -> Result<Target, String> {
    match args {
        ["static", root, options @ ..] => Site::open(&dir.join(root), options).map(Target::Static),
        // A single name can still refer to a pre-existing pool called "static".
        [name] if pools.contains_key(*name) => Ok(Target::Proxy(Arc::clone(&pools[*name]))),
        ["static", ..] => Err("expected static <directory> [spa | index <filename> ...]".to_owned()),
        [name] if valid_pool_name(name) => Err(format!("unknown pool '{name}'")),
        [url, options @ ..] => Ok(Target::Proxy(Arc::new(Pool::new(
            vec![parse_upstream(url, options, dir)?],
            None,
        )))),
        _ => Err(
            "expected a pool, http:// or https:// upstream, or static <directory> [spa | index <filename> ...]".to_owned(),
        ),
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

pub(crate) fn parse_duration(value: &str, field: &str) -> Result<Duration, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_acme_clients_share_alias_policy_but_have_independent_state() {
        pingora::tls::install_default_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plainroute.conf");
        let text = "site web.test www.test {\nhttps auto staging\nproxy http://127.0.0.1:8080\n}\n\
            site api.test {\nhttps auto admin@example.test staging\nproxy http://127.0.0.1:8081\n}\n\
            acme_email owner@example.test";
        let config = Config::load(text, &path, None).unwrap();
        assert_eq!(config.listeners.automatic.len(), 3);
        assert_eq!(config.listeners.addresses.len(), 2);
        assert!(Arc::ptr_eq(
            &config.sites["web.test"],
            &config.sites["www.test"]
        ));
        let next = Config::load(
            &text.replace("www.test", "alias.test"),
            &path,
            Some(&config),
        )
        .unwrap();
        let old = &config.listeners.automatic;
        let new = &next.listeners.automatic;
        assert!(Arc::ptr_eq(&old["web.test"], &new["web.test"]));
        assert!(!Arc::ptr_eq(&old["web.test"], &old["www.test"]));
        assert!(!new.contains_key("www.test"));
        assert!(!dir.path().join(".plainroute-acme").exists());
    }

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
            ("pool api {\nserver ftp://example.test\n}", 4, "http://"),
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
