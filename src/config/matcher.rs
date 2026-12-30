//! Compile conditions on reload. Optional predicates never run for ordinary routes.
use http::{HeaderName, Method};
use pingora::http::RequestHeader;
use regex::{Regex, RegexBuilder};
use std::{path::Path, sync::Arc, time::Duration};

#[derive(Debug, Default)]
pub struct Conditions {
    expression: Option<Regex>,
    methods: Vec<Method>,
    headers: Vec<(HeaderName, String)>,
    query: Vec<(String, String)>,
    pub auth: Option<crate::auth::Auth>,
    pub ttl: Option<Duration>,
}

pub type Pending<'a> = (usize, &'a str, Vec<&'a str>, Option<Arc<Conditions>>);

impl Conditions {
    pub fn conditional(&self) -> bool {
        !self.methods.is_empty() || !self.headers.is_empty() || !self.query.is_empty()
    }

    pub fn regex(&self) -> bool {
        self.expression.is_some()
    }

    pub fn matches(&self, path: &str, request: Option<&RequestHeader>) -> bool {
        if self.expression.as_ref().is_some_and(|r| !r.is_match(path)) {
            return false;
        }
        if !self.conditional() {
            return true;
        }
        let Some(req) = request else {
            return false;
        };
        if !self.methods.is_empty() && !self.methods.contains(&req.method) {
            return false;
        }
        self.headers.iter().all(|(name, value)| {
            let mut fields = req.headers.get_all(name).iter();
            fields
                .next()
                .is_some_and(|v| v.as_bytes() == value.as_bytes())
                && fields.next().is_none()
        }) && self.query.iter().all(|(name, value)| {
            let mut values = url::form_urlencoded::parse(req.uri.query().unwrap_or("").as_bytes())
                .filter(|(k, _)| k == name);
            values.next().is_some_and(|(_, v)| v == *value) && values.next().is_none()
        })
    }

    pub fn parse<'a>(
        start: usize,
        spec: &[&'a str],
        lines: &mut impl Iterator<Item = (usize, &'a str)>,
        dir: &Path,
    ) -> Result<Pending<'a>, String> {
        let mut rule = Self::default();
        let prefix = match spec {
            ["route", path, "{"] if path.starts_with('/') && !path.contains('?') => *path,
            ["route", "regex", pattern, "{"] => {
                rule.expression = Some(
                    RegexBuilder::new(pattern)
                        .size_limit(1024 * 1024)
                        .build()
                        .map_err(|_| format!("line {start}: invalid or oversized route regex"))?,
                );
                "/"
            }
            _ => {
                return Err(format!(
                    "line {start}: expected route /path {{ or route regex <pattern> {{"
                ));
            }
        };
        let mut target = None;
        for (n, line) in lines {
            let words: Vec<_> = line.split_whitespace().collect();
            let err = |e: &str| format!("line {n}: {e}");
            match words.as_slice() {
                ["}"] => {
                    let args = target.ok_or_else(|| err("route needs a proxy or static target"))?;
                    return Ok((start, prefix, args, Some(Arc::new(rule))));
                }
                ["method", methods @ ..] if rule.methods.is_empty() && !methods.is_empty() => {
                    for m in methods {
                        let m =
                            Method::from_bytes(m.as_bytes()).map_err(|_| err("invalid method"))?;
                        if rule.methods.contains(&m) {
                            return Err(err("duplicate method"));
                        }
                        rule.methods.push(m);
                    }
                }
                ["header", key, value] => {
                    let key = HeaderName::from_bytes(key.as_bytes())
                        .map_err(|_| err("invalid header name"))?;
                    if rule.headers.iter().any(|(k, _)| k == key) {
                        return Err(err("duplicate header condition"));
                    }
                    rule.headers.push((key, value.to_string()));
                }
                ["query", key, value] => {
                    if rule.query.iter().any(|(k, _)| k == key) {
                        return Err(err("duplicate query condition"));
                    }
                    rule.query.push((key.to_string(), value.to_string()));
                }
                ["auth", ..] if rule.auth.is_none() => {
                    rule.auth = Some(crate::auth::Auth::parse(&words, dir).map_err(|e| err(&e))?)
                }
                ["cache", value] if rule.ttl.is_none() => {
                    rule.ttl = Some(if *value == "off" {
                        Duration::ZERO
                    } else {
                        crate::content::ttl(value).map_err(|e| err(&e))?
                    });
                }
                ["proxy", args @ ..]
                    if target.is_none() && !args.is_empty() && args[0] != "static" =>
                {
                    target = Some(args.to_vec())
                }
                ["static", _, ..] if target.is_none() && !rule.regex() => target = Some(words),
                _ => return Err(err("invalid or duplicate route option")),
            }
        }
        Err(format!("line {start}: unterminated route"))
    }
}
