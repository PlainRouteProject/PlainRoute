//! Translate a deliberately small HTTP subset, preserving useful draft material
//! for unsupported configurations without returning a successful conversion.
use super::{Node, Report, authority, literal};
use crate::{headers::Headers, listeners::valid_name};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

type Bind = (SocketAddr, bool);

pub(super) fn setting(n: &Node) -> Option<String> {
    let [v] = n.args() else { return None };
    let end = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let amount = v[..end].parse::<u64>().ok()?;
    let unit = &v[end..];
    if n.name() == "client_max_body_size" {
        let suffix = match unit {
            "" => "",
            "k" | "K" => "KiB",
            "m" | "M" => "MiB",
            "g" | "G" => "GiB",
            _ => return None,
        };
        if amount == 0 {
            return Some("limit body unlimited".into());
        }
        let size = format!("{amount}{suffix}");
        return crate::policy::size(&size).map(|_| format!("limit body {size}"));
    }
    let kind = match n.name() {
        "proxy_connect_timeout" => "connect",
        "proxy_read_timeout" => "read",
        "proxy_send_timeout" => "write",
        _ => return None,
    };
    if amount == 0 {
        return None;
    }
    let value = match unit {
        "ms" => format!("{amount}ms"),
        "" | "s" => format!("{amount}s"),
        "m" => format!("{}s", amount.checked_mul(60)?),
        "h" => format!("{}s", amount.checked_mul(3600)?),
        _ => return None,
    };
    Some(format!("timeout {kind} {value}"))
}

fn bind(raw: &str) -> Option<SocketAddr> {
    let addr: SocketAddr = if let Ok(port) = raw.parse::<u16>() {
        ([0, 0, 0, 0], port).into()
    } else if let Some(port) = raw.strip_prefix("*:") {
        ([0, 0, 0, 0], port.parse().ok()?).into()
    } else {
        raw.parse().ok()?
    };
    (addr.port() != 0).then_some(addr)
}

#[derive(Default)]
struct Settings {
    lines: Vec<String>,
    unique: BTreeSet<String>,
    headers: Headers,
    forwarded_name: Option<String>,
}

impl Settings {
    fn add(&mut self, n: &Node, line: String, r: &mut Report) {
        // Request headers can repeat with different names, validated by Headers.
        if !line.starts_with("request_header ")
            && !self
                .unique
                .insert(line.rsplit_once(' ').unwrap().0.to_owned())
        {
            r.issue(n, "duplicate or conflicting site setting");
        } else {
            self.lines.push(line)
        }
    }

    fn parse(&mut self, n: &Node, wildcard: bool, r: &mut Report) {
        if n.children.is_some() {
            return r.unsupported(n);
        }
        let line = match (n.name(), n.args_str().as_slice()) {
            ("proxy_http_version", ["1.1"]) => return,
            ("proxy_set_header", [name, value]) => {
                match (name.to_ascii_lowercase().as_str(), *value) {
                    ("host", "$host") if !wildcard => "preserve_host name".into(),
                    ("host", "$http_host") => "preserve_host on".into(),
                    // Plainroute sets these from the request and its trusted peer.
                    ("x-forwarded-host", "$host") => {
                        self.forwarded_name =
                            Some(n.issue("X-Forwarded-Host $host needs Host $host"));
                        return;
                    }
                    ("x-forwarded-port", "$server_port")
                    | ("x-real-ip", "$remote_addr")
                    | ("x-forwarded-for", "$proxy_add_x_forwarded_for")
                    | ("x-forwarded-proto", "$scheme")
                    | ("upgrade", "$http_upgrade")
                    | ("connection", "upgrade") => return,
                    _ if literal(name)
                        && literal(value)
                        && *value != "-"
                        && self.headers.parse(&["request_header", name, value]).is_ok() =>
                    {
                        format!("request_header {name} {value}")
                    }
                    _ => return r.unsupported(n),
                }
            }
            ("access_log" | "error_log", [file])
                if literal(file)
                    && !matches!(*file, "stderr" | "off")
                    && !file.starts_with("syslog:") =>
            {
                format!("{} {file}", n.name())
            }
            _ => match setting(n) {
                Some(s) => s,
                None => return r.unsupported(n),
            },
        };
        self.add(n, line, r);
    }
}

pub(super) struct Server<'a> {
    source: &'a Node,
    names: Vec<String>,
    sockets: BTreeSet<Bind>,
    settings: Settings,
    routes: BTreeMap<String, String>,
    redirect: Option<u16>,
}

impl<'a> Server<'a> {
    pub(super) fn parse(source: &'a Node, entries: &[Node], r: &mut Report) -> Option<Self> {
        let mut names = Vec::new();
        let mut sockets = BTreeSet::new();
        let mut defaults = 0;
        let mut cert = None;
        let mut key = None;
        let mut root = None;
        let mut index = None;
        let mut statements = Vec::new();
        for n in entries {
            match (n.name(), n.args_str().as_slice(), n.children.is_none()) {
                ("listen", [listen, opts @ ..], true) if let Some(addr) = bind(listen) => {
                    if !sockets.insert((addr, opts.contains(&"ssl")))
                        || !opts.iter().all(|o| {
                            matches!(*o, "ssl" | "default_server")
                                || (*o == "ipv6only=on" && addr.is_ipv6())
                        })
                    {
                        r.issue(n, "unsupported listener options or repeated address");
                    }
                    defaults += usize::from(opts.contains(&"default_server"));
                }
                ("server_name", args, true) if names.is_empty() && !args.is_empty() => {
                    for name in args {
                        if valid_name(name) {
                            names.push(name.to_ascii_lowercase());
                        } else if *name == "_" && args.len() == 1 {
                            names.push("*".into());
                        } else {
                            r.issue(n, "expected exact DNS names");
                        }
                    }
                }
                ("ssl_certificate", [path], true) if literal(path) && cert.is_none() => {
                    cert = Some(*path)
                }
                ("ssl_certificate_key", [path], true) if literal(path) && key.is_none() => {
                    key = Some(*path)
                }
                ("root", [path], true) if literal(path) && root.is_none() => root = Some(*path),
                ("index", args, true)
                    if !args.is_empty()
                        && index.is_none()
                        && args.iter().all(|s| {
                            !s.is_empty()
                                && !s.starts_with('.')
                                && s.bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
                        }) =>
                {
                    index = Some(args.join(" "))
                }
                _ => statements.push(n),
            }
        }
        if sockets.is_empty() {
            sockets.insert((([0, 0, 0, 0], 80).into(), false));
        }
        if names.is_empty() {
            if defaults == 0 {
                r.issue(source, "missing server_name or explicit default_server");
            }
            names.push("*".into());
        }
        let wildcard = names == ["*"];
        if wildcard && defaults != sockets.len() {
            r.issue(source, "fallback must be default_server on every listener");
        } else if !wildcard && defaults != 0 {
            r.issue(
                source,
                "use a dedicated unnamed default_server for fallback traffic",
            );
        }
        let mut server = Self {
            source,
            names,
            sockets,
            settings: Settings::default(),
            routes: BTreeMap::new(),
            redirect: None,
        };
        let secure = server.sockets.iter().any(|(_, tls)| *tls);
        match (secure, cert, key) {
            (true, Some(c), Some(k)) if !wildcard => {
                server.settings.lines.push(format!("https {c} {k}"))
            }
            (false, None, None) => {}
            _ => r.issue(
                source,
                "HTTPS needs a named site, a TLS listener and one certificate/key pair",
            ),
        }
        let locations = statements.iter().filter(|n| n.name() == "location").count();
        let mut paths = BTreeSet::new();
        let server_headers = statements.iter().any(|n| n.name() == "proxy_set_header");
        let mut try_files = false;
        let mut conditional = false;
        let mut fallback = false;
        for n in statements {
            match (n.name(), n.args_str().as_slice(), n.children.as_deref()) {
                ("location", [path], Some(body))
                    if literal(path) && path.starts_with('/') && !path.contains('?') =>
                {
                    if !paths.insert(*path) {
                        r.issue(n, "duplicate location");
                        continue;
                    }
                    // Nginx inherits proxy_set_header only when none are set at
                    // this level. Flattening both scopes would change the request.
                    if server_headers && body.iter().any(|item| item.name() == "proxy_set_header") {
                        r.issue(
                            n,
                            "proxy_set_header at server and location levels requires manual review",
                        );
                    }
                    if !path.ends_with('/') {
                        r.issue(n, "Plainroute uses path segment boundaries for prefixes");
                    }
                    let mut proxy = false;
                    for sub in body {
                        match (
                            sub.name(),
                            sub.args_str().as_slice(),
                            sub.children.is_none(),
                        ) {
                            ("proxy_pass", [url], true) => {
                                proxy = true;
                                if let Some(target) = target(url, r) {
                                    if server.routes.insert((*path).into(), target).is_some() {
                                        r.issue(sub, "duplicate proxy route");
                                    }
                                } else {
                                    r.issue(
                                        sub,
                                        "expected HTTP(S) authority or upstream without a URI",
                                    );
                                }
                            }
                            ("try_files", ["$uri", "$uri/", "=404"], true)
                                if *path == "/" && !try_files =>
                            {
                                try_files = true
                            }
                            _ if locations == 1 && *path == "/" => {
                                server.settings.parse(sub, wildcard, r)
                            }
                            _ => r.issue(sub, "location-specific policy requires manual review"),
                        }
                    }
                    if !proxy && (*path != "/" || root.is_none()) {
                        r.issue(
                            n,
                            "location needs a proxy_pass or a server-level static root",
                        );
                    }
                }
                ("return", [code, "https://$host$request_uri"], None)
                    if server.redirect.is_none()
                        && matches!(*code, "301" | "302" | "307" | "308") =>
                {
                    server.redirect = code.parse().ok()
                }
                // Common Certbot redirect guard for an exact, single host.
                ("if", ["($host", "=", host], Some([item]))
                    if !conditional
                        && server.redirect.is_none()
                        && server.names.len() == 1
                        && host
                            .strip_suffix(')')
                            .is_some_and(|h| h.eq_ignore_ascii_case(&server.names[0]))
                        && item.name() == "return"
                        && item.children.is_none()
                        && item.args() == ["301", "https://$host$request_uri"] =>
                {
                    conditional = true;
                    server.redirect = Some(301);
                }
                ("return", ["404"], None) if conditional && !fallback => fallback = true,
                _ => server.settings.parse(n, wildcard, r),
            }
        }
        if let Some(issue) = server.settings.forwarded_name.take()
            && !server
                .settings
                .lines
                .iter()
                .any(|line| line == "preserve_host name")
        {
            r.record(issue);
        }
        if conditional && !fallback {
            r.issue(source, "conditional redirect needs a fallback");
        }
        if let Some(dir) = root {
            let indices = index.unwrap_or_else(|| "index.html".into());
            if server
                .routes
                .insert("/".into(), format!("static {dir} index {indices}"))
                .is_some()
            {
                r.issue(source, "static root conflicts with proxy");
            }
        } else if index.is_some() || try_files {
            r.issue(source, "missing static root");
        }
        if server.redirect.is_some() {
            if secure || wildcard || !server.routes.is_empty() || !server.settings.lines.is_empty()
            {
                r.issue(source, "expected a dedicated plaintext redirect server");
                return None;
            }
        } else if server.routes.is_empty() {
            r.issue(source, "missing proxy or static route");
            return None;
        }
        Some(server)
    }

    fn key(&self) -> Vec<String> {
        let mut key = self.names.clone();
        key.sort();
        key
    }
}

fn target(url: &str, r: &Report) -> Option<String> {
    let (scheme, host) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https") || !authority(host) {
        return None;
    }
    if r.pools.contains_key(host) {
        return (scheme == "http").then(|| host.into());
    }
    Some(url.into())
}

pub(super) fn combine(servers: Vec<Server<'_>>, r: &mut Report) {
    let mut redirects = BTreeMap::new();
    let mut sites = Vec::new();
    for s in servers {
        if s.redirect.is_some() {
            if let Some(dup) = redirects.insert(s.key(), s) {
                r.issue(dup.source, "duplicate redirect server");
            }
        } else {
            sites.push(s);
        }
    }
    let mut seen = BTreeSet::new();
    for site in &mut sites {
        if site.names.iter().any(|n| !seen.insert(n.clone())) {
            r.issue(site.source, "duplicate site name");
        }
        let tls = site.sockets.iter().any(|(_, secure)| *secure);
        let plain = site.sockets.iter().any(|(_, secure)| !*secure);
        if tls && plain {
            site.settings.lines.push("redirect https off".into());
        } else if tls && let Some(redir) = redirects.remove(&site.key()) {
            if !site.sockets.iter().any(|(bind, _)| bind.port() == 443) {
                r.issue(redir.source, "redirect needs a TLS listener on 443");
            }
            site.settings
                .lines
                .push(format!("redirect https {}", redir.redirect.unwrap()));
            site.sockets.extend(redir.sockets);
        }
        for &(addr, secure) in &site.sockets {
            if r.listeners.contains(&(addr, !secure)) {
                r.issue(site.source, "one address cannot bind both protocols");
            }
            r.listeners.insert((addr, secure));
        }
    }
    for s in redirects.values() {
        r.issue(s.source, "redirect needs a matching HTTPS site");
    }
    if r.listeners.len() > 256 {
        r.record("too many distinct listeners to compare site coverage".into());
        return;
    }
    for site in sites {
        let mut lines = site.settings.lines;
        let v4 = site.sockets.iter().any(|(addr, _)| addr.is_ipv4());
        let v6 = site.sockets.iter().any(|(addr, _)| addr.is_ipv6());
        let tls = site.sockets.iter().any(|(_, secure)| *secure);
        if v4 != v6 && r.listeners.iter().any(|(a, _)| a.is_ipv4() != v4) {
            lines.push(if v4 { "ip ipv4" } else { "ip ipv6" }.into());
        }
        if !tls && r.listeners.iter().any(|(_, secure)| *secure) {
            lines.push("http_only on".into());
        }
        if r.listeners.iter().any(|b @ (addr, secure)| {
            (!secure || tls) && (if addr.is_ipv4() { v4 } else { v6 }) && !site.sockets.contains(b)
        }) {
            r.issue(
                site.source,
                "other sites bind extra addresses or ports for the same protocol and IP family",
            );
        }
        for (path, dest) in site.routes {
            lines.push(if path != "/" {
                format!("route {path} -> {dest}")
            } else if dest.starts_with("static ") {
                dest
            } else {
                format!("proxy {dest}")
            });
        }
        r.sites.push(format!(
            "site {} {{\n    {}\n}}\n",
            site.names.join(" "),
            lines.join("\n    ")
        ));
    }
}
