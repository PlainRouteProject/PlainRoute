//! Offline importer for common HTTP server blocks. Only emit a full candidate
//! when every directive was accounted for. Partial output is explicit opt-in.
mod parse;
mod site;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const USAGE: &str = "usage: plainroute migrate nginx <file-or-directory> [--check|--draft]";

pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    if args.next().as_deref() != Some("nginx") {
        return Err(USAGE.into());
    }
    let path = args.next().ok_or(USAGE)?;
    let mode = args.next();
    if args.next().is_some() || !matches!(mode.as_deref(), None | Some("--check" | "--draft")) {
        return Err(USAGE.into());
    }
    let mut report = Report::default();
    let nodes = parse::read(Path::new(&path), &mut report)?;
    let candidate = report.convert(&nodes);
    eprintln!(
        "nginx migration: {} server block(s), {} site(s), {} pool(s), {} issue(s)",
        report.servers,
        report.sites.len(),
        report.pools.len(),
        report.issue_count
    );
    for diagnostic in &report.issues {
        eprintln!("{diagnostic}");
    }
    if report.issue_count > 100 {
        eprintln!("... {} additional issue(s)", report.issue_count - 100);
    }
    if report.issue_count != 0 || report.sites.is_empty() {
        if mode.as_deref() == Some("--draft") {
            print!(
                "# Incomplete migration. Review stderr and remove this guard after editing.\nmigration_review_required\n{candidate}"
            );
        }
        return Err("migration requires manual review".into());
    }
    eprintln!(
        "Review routing, listener scope, forwarding headers, TLS and defaults. Run plainroute check on the destination host."
    );
    if mode.as_deref() != Some("--check") {
        print!("{candidate}");
    }
    Ok(())
}

#[derive(Debug)]
struct Node {
    file: Arc<PathBuf>,
    line: usize,
    words: Vec<String>,
    children: Option<Vec<Node>>,
}

impl Node {
    fn name(&self) -> &str {
        &self.words[0]
    }
    fn args(&self) -> &[String] {
        &self.words[1..]
    }
    fn args_str(&self) -> Vec<&str> {
        self.args().iter().map(String::as_str).collect()
    }
    fn issue(&self, why: &str) -> String {
        let name = if self.name().len() < 80
            && self
                .name()
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            self.name()
        } else {
            "directive"
        };
        format!("{}: line {}: {name}: {why}", self.file.display(), self.line)
    }
}

fn literal(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(['#', '{', '}', '$'])
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[derive(Default)]
struct Report {
    issue_count: usize,
    issues: Vec<String>,
    servers: usize,
    sites: Vec<String>,
    pools: BTreeMap<String, String>,
    listeners: BTreeSet<(SocketAddr, bool)>,
    defaults: Vec<String>,
}

impl Report {
    fn record(&mut self, message: String) {
        self.issue_count += 1;
        if self.issues.len() < 100 {
            self.issues.push(message);
        }
    }

    fn issue(&mut self, node: &Node, why: &str) {
        self.record(node.issue(why));
    }
    fn unsupported(&mut self, node: &Node) {
        self.issue(node, "unsupported directive or arguments");
    }

    fn convert(&mut self, nodes: &[Node]) -> String {
        let mut blocks = Vec::new();
        for n in nodes {
            if n.name() == "http"
                && n.args().is_empty()
                && let Some(entries) = &n.children
            {
                blocks.extend(entries);
            } else {
                blocks.push(n);
            }
        }
        for node in &blocks {
            if node.name() == "upstream" {
                self.pool(node);
            }
        }
        let mut servers = Vec::new();
        let mut defaults = BTreeSet::new();
        for n in blocks {
            if matches!(
                n.name(),
                "worker_processes"
                    | "client_max_body_size"
                    | "proxy_connect_timeout"
                    | "proxy_read_timeout"
                    | "proxy_send_timeout"
            ) && !defaults.insert(n.name())
            {
                self.issue(n, "duplicate default setting");
                continue;
            }
            match (n.name(), n.args_str().as_slice(), n.children.as_deref()) {
                ("server", [], Some(entries)) => {
                    self.servers += 1;
                    if let Some(server) = site::Server::parse(n, entries, self) {
                        servers.push(server);
                    }
                }
                ("upstream", _, _) => {}
                ("worker_processes", [n], None)
                    if *n == "auto" || n.parse::<u16>().is_ok_and(|v| (1..=256).contains(&v)) =>
                {
                    self.defaults.push(format!("workers {n}"))
                }
                ("events", [], Some([])) => {}
                (
                    "client_max_body_size"
                    | "proxy_connect_timeout"
                    | "proxy_read_timeout"
                    | "proxy_send_timeout",
                    [_],
                    None,
                ) => {
                    if let Some(line) = site::setting(n)
                        && line != "limit body unlimited"
                    {
                        self.defaults.push(line)
                    } else {
                        self.unsupported(n)
                    }
                }
                _ => self.unsupported(n),
            }
        }
        site::combine(servers, self);
        if self.sites.is_empty() {
            self.record("no convertible HTTP sites".into());
        }
        let mut result = String::new();
        for (addr, secure) in &self.listeners {
            let protocol = if *secure { "https" } else { "http" };
            result.push_str(&format!("listen {addr} {protocol}\n"));
        }
        // Nginx does not share Plainroute's default timeouts and body limit.
        for (key, value) in [
            ("limit body", "1MiB"),
            ("timeout connect", "60s"),
            ("timeout read", "60s"),
            ("timeout write", "60s"),
        ] {
            if !self.defaults.iter().any(|line| line.starts_with(key)) {
                self.defaults.push(format!("{key} {value}"));
            }
        }
        for line in &self.defaults {
            result.push_str(line);
            result.push('\n');
        }
        for block in self.pools.values().chain(&self.sites) {
            result.push('\n');
            result.push_str(block);
        }
        result
    }

    fn pool(&mut self, n: &Node) {
        let ([name], Some(items)) = (n.args(), &n.children) else {
            return self.unsupported(n);
        };
        if !name.starts_with(|c: char| c.is_ascii_alphabetic())
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return self.issue(n, "expected a simple upstream name");
        }
        let mut out = format!("pool {name} {{\n");
        let mut peers = BTreeSet::new();
        let mut least = false;
        for entry in items {
            match (
                entry.name(),
                entry.args_str().as_slice(),
                entry.children.is_none(),
            ) {
                ("least_conn", [], true) if !least => {
                    least = true;
                    out.push_str("    balance least_connections\n");
                }
                ("server", [addr, args @ ..], true) if authority(addr) && peers.insert(*addr) => {
                    out.push_str(&format!("    server http://{addr}"));
                    match args {
                        [] => {}
                        [opt]
                            if let Some(w) = opt.strip_prefix("weight=")
                                && w.parse::<u16>().is_ok_and(|v| v > 0) =>
                        {
                            out.push_str(&format!(" weight {w}"))
                        }
                        _ => self.issue(entry, "unsupported upstream server options"),
                    }
                    out.push('\n');
                }
                _ => self.unsupported(entry),
            }
        }
        if peers.is_empty() {
            return self.issue(n, "no convertible upstream servers");
        }
        out.push_str("}\n");
        if self.pools.insert(name.clone(), out).is_some() {
            self.issue(n, "duplicate upstream name");
        }
    }
}

fn authority(s: &str) -> bool {
    literal(s)
        && !s.contains(['@', '/', '\\', '?'])
        && !s.ends_with(':')
        && s.parse::<http::uri::Authority>().is_ok()
        && url::Url::parse(&format!("http://{s}"))
            .is_ok_and(|url| url.host().is_some() && url.port() != Some(0))
}
