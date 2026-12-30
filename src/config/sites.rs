//! Parse one site once. Aliases share the same settings, policies and log files.
use super::parse_duration;
use crate::{
    access_log::Logs,
    headers::{Headers, Host},
    listeners,
    rules::Rule,
};
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Default)]
pub struct Site {
    pub name: String,
    pub auth: Option<crate::auth::Auth>,
    pub route_auth: bool,
    pub metrics: Option<std::sync::Arc<crate::metrics::Metrics>>,
    pub policy: crate::policy::Policy,
    pub connect: Option<Duration>,
    pub read: Option<Duration>,
    pub write: Option<Duration>,
    // None inherits the global limit. Some(None) explicitly removes it.
    pub body: Option<Option<usize>>,
    pub headers: Headers,
    pub rules: Vec<Rule>,
    pub redirect: Option<(u16, Option<u16>)>,
    pub logs: Logs,
    pub http_only: bool,
    ipv6: Option<bool>,
}

impl Site {
    pub fn allows(&self, local: Option<IpAddr>, secure: bool) -> bool {
        !(secure && self.http_only)
            && self
                .ipv6
                .is_none_or(|v6| local.is_some_and(|ip| ip.to_canonical().is_ipv6() == v6))
    }
}

pub struct Block<'a> {
    pub names: Vec<&'a str>,
    pub routes: Vec<super::matcher::Pending<'a>>,
    pub site: Site,
    pub https: Option<(usize, Vec<&'a str>)>,
}

pub fn parse<'a>(
    names: &[&'a str],
    start: usize,
    lines: &mut impl Iterator<Item = (usize, &'a str)>,
    dir: &Path,
) -> Result<Block<'a>, String> {
    let wildcard = names == ["*"];
    if names.is_empty() || (!wildcard && !names.iter().all(|n| listeners::valid_name(n))) {
        return Err(format!(
            "line {start}: expected site <domain> [alias ...] {{ or site * {{"
        ));
    }
    let mut site = Site::default();
    let mut routes = Vec::new();
    let mut https = None;
    let mut seen = std::collections::HashSet::new();
    while let Some((number, line)) = lines.next() {
        let p: Vec<_> = line.split_whitespace().collect();
        let err = |e: &str| format!("line {number}: {e}");
        let mut once = |key: &'static str| {
            if seen.insert(key) {
                Ok(())
            } else {
                Err(err(&format!("duplicate {key}")))
            }
        };
        match p.as_slice() {
            ["}"] => {
                if routes.is_empty() {
                    return Err(format!("line {start}: site needs a proxy, static or route"));
                }
                if site.http_only && https.is_some() {
                    return Err(err("http_only conflicts with https"));
                }
                if https.is_some() && !seen.contains("redirect https") {
                    site.redirect = Some((301, None));
                }
                return Ok(Block {
                    names: names.to_vec(),
                    routes,
                    site,
                    https,
                });
            }
            ["auth", ..] => {
                once("auth")?;
                site.auth = Some(crate::auth::Auth::parse(&p, dir).map_err(|e| err(&e))?);
            }
            ["route", _, "{"] | ["route", "regex", _, "{"] => {
                let route = super::matcher::Conditions::parse(number, &p, lines, dir)?;
                site.route_auth |= route.3.as_ref().is_some_and(|c| c.auth.is_some());
                routes.push(route);
            }
            ["proxy", target @ ..]
                if !target.is_empty() && !matches!(target, ["static", _, ..]) =>
            {
                routes.push((number, "/", target.to_vec(), None))
            }
            ["static", _, ..] => routes.push((number, "/", p, None)),
            ["route", path, "->", target @ ..]
                if path.starts_with('/') && !target.is_empty() && !path.contains('?') =>
            {
                routes.push((number, *path, target.to_vec(), None))
            }
            ["timeout", kind, value] => {
                let field = match *kind {
                    "connect" => &mut site.connect,
                    "read" => &mut site.read,
                    "write" => &mut site.write,
                    _ => return Err(err("expected timeout connect, read or write")),
                };
                if field.is_some() {
                    return Err(err("duplicate timeout"));
                }
                *field = Some(parse_duration(value, "timeout").map_err(|e| err(&e))?);
            }
            ["limit", "rate" | "connections", ..] => site.policy.parse(&p).map_err(err)?,
            ["limit", "body", value] => {
                once("limit body")?;
                site.body = Some(match *value {
                    "unlimited" => None,
                    v => Some(
                        crate::policy::size(v)
                            .filter(|n| *n > 0)
                            .ok_or_else(|| err("expected a positive body limit or unlimited"))?,
                    ),
                });
            }
            ["ip", family] => {
                once("ip")?;
                site.ipv6 = match *family {
                    "ipv4" => Some(false),
                    "ipv6" => Some(true),
                    "both" => None,
                    _ => return Err(err("expected ip ipv4, ipv6 or both")),
                }
            }
            ["http_only", "on"] => {
                once("http_only")?;
                site.http_only = true;
            }
            ["https", args @ ..] if !wildcard => {
                once("https")?;
                https = Some((number, args.to_vec()));
            }
            ["redirect", target, tail @ ..]
                if *target == "https" || target.starts_with("https:") =>
            {
                once("redirect https")?;
                if wildcard {
                    return Err(err("HTTPS redirects require named sites"));
                }
                let port = if *target == "https" {
                    None
                } else {
                    Some(
                        target[6..]
                            .parse::<u16>()
                            .ok()
                            .filter(|n| *n > 0)
                            .ok_or_else(|| err("invalid HTTPS redirect port"))?,
                    )
                };
                let code = match tail {
                    [] => 301,
                    ["off"] if port.is_none() => continue,
                    [v] => v
                        .parse::<u16>()
                        .ok()
                        .filter(|n| matches!(n, 301 | 302 | 303 | 307 | 308))
                        .ok_or_else(|| err("invalid redirect status"))?,
                    _ => return Err(err("expected redirect https[:port] [status]")),
                };
                site.redirect = Some((code, port));
            }
            ["redirect" | "rewrite", ..] => site.rules.push(Rule::parse(&p).map_err(err)?),
            ["preserve_host", mode] => {
                once("preserve_host")?;
                site.headers.preserve = match *mode {
                    "on" => Host::Authority,
                    "name" if !wildcard => Host::Name,
                    "off" => Host::Upstream,
                    _ => {
                        return Err(err(
                            "expected preserve_host on, off or name (named site only)",
                        ));
                    }
                };
            }
            ["request_header" | "response_header", ..] => site.headers.parse(&p).map_err(err)?,
            ["access_log" | "error_log", value] => {
                site.logs.configure(p[0], value, dir).map_err(|e| err(&e))?;
            }
            _ => return Err(err(&format!("invalid site directive '{}'", p[0]))),
        }
    }
    Err(format!("line {start}: unterminated site"))
}
