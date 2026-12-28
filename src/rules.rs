use pingora::http::ResponseHeader;
use pingora::prelude::*;

#[derive(Debug, Clone)]
pub struct Rule {
    from: String,
    to: String,
    status: Option<u16>,
}

fn local(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains(['\\', '?', '#'])
        && !path.split('/').any(|s| {
            matches!(
                percent_encoding::percent_decode_str(s)
                    .decode_utf8_lossy()
                    .as_ref(),
                "." | ".."
            )
        })
        && path.parse::<http::uri::PathAndQuery>().is_ok()
}

impl Rule {
    pub fn parse(parts: &[&str]) -> Result<Self, &'static str> {
        let (from, to, status) = match parts {
            ["rewrite", from, "->", to] => (*from, *to, None),
            ["redirect", from, "->", to] => (*from, *to, Some(308)),
            ["redirect", from, "->", to, code] => (
                *from,
                *to,
                Some(
                    code.parse::<u16>()
                        .ok()
                        .filter(|n| matches!(n, 301 | 302 | 303 | 307 | 308))
                        .ok_or("expected redirect status 301, 302, 303, 307 or 308")?,
                ),
            ),
            _ => return Err("expected rewrite /old -> /new or redirect /old -> /new [308]"),
        };
        if !local(from) || (from.len() > 1 && from.ends_with('/')) {
            return Err("expected a /path prefix without a trailing slash");
        }
        let absolute = to.starts_with("https://");
        if absolute && status.is_some() {
            let url = url::Url::parse(to).map_err(|_| "invalid HTTPS redirect URL")?;
            if url.host_str().is_some_and(|host| host.contains('$'))
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || to.contains('\\')
            {
                return Err("expected an HTTPS URL without credentials, query or fragment");
            }
        } else if !local(to) {
            return Err("expected a local /path or an https:// redirect");
        }
        if from == to {
            return Err("rule would loop");
        }
        Ok(Self {
            from: from.into(),
            to: to.into(),
            status,
        })
    }

    fn matches(&self, path: &str) -> bool {
        self.from == "/"
            || path == self.from
            || path
                .strip_prefix(&self.from)
                .is_some_and(|s| s.starts_with('/'))
    }

    fn destination(&self, path: &str, query: Option<&str>) -> String {
        let suffix = if self.from == "/" {
            path
        } else {
            &path[self.from.len()..]
        };
        let mut result = if suffix.is_empty() {
            self.to.clone()
        } else {
            format!("{}{suffix}", self.to.trim_end_matches('/'))
        };
        if let Some(q) = query {
            result.push('?');
            result.push_str(q);
        }
        result
    }
}

fn best<'a>(rules: &'a [Rule], path: &str, https: bool) -> Option<&'a Rule> {
    rules
        .iter()
        .filter(|r| r.matches(path) && !(https && r.to.starts_with("https://")))
        .max_by_key(|r| r.from.len())
}

// Build the effective table once and validate cycles across both scopes.
pub fn inherit(rules: &mut Vec<Rule>, global: &[Rule]) -> Result<(), String> {
    let local_count = rules.len();
    for rule in global {
        if !rules[..local_count].iter().any(|r| r.from == rule.from) {
            rules.push(rule.clone());
        }
    }
    validate(rules)
}

pub fn validate(rules: &[Rule]) -> Result<(), String> {
    for (i, rule) in rules.iter().enumerate() {
        if rules[..i].iter().any(|r| r.from == rule.from) {
            return Err(format!("duplicate rule for {}", rule.from));
        }
        for secure in [false, true] {
            let mut path = rule.from.clone();
            let mut seen = std::collections::HashSet::new();
            while let Some(next) = best(rules, &path, secure) {
                if next.status.is_none() || next.to.starts_with("https://") {
                    break;
                }
                if !seen.insert(&next.from) {
                    return Err(format!("redirect loop starting at {}", rule.from));
                }
                path = next.destination(&path, None);
            }
        }
    }
    Ok(())
}

// Only use a configured name. Client-supplied ports and arbitrary Host values
// must never become part of the authority of an HTTPS redirect.
pub async fn upgrade(
    session: &mut Session,
    name: &str,
    status: u16,
    port: Option<u16>,
) -> Result<()> {
    let origin = match port {
        Some(p) => format!("https://{name}:{p}"),
        None => format!("https://{name}"),
    };
    let uri = session
        .req_header()
        .uri
        .path_and_query()
        .map_or("/", |s| s.as_str());
    if !uri.starts_with('/') || uri.contains('\\') {
        return crate::headers::error(session, 400).await;
    }
    let mut response = ResponseHeader::build(status, Some(2))?;
    response.insert_header("Location", format!("{origin}{uri}"))?;
    response.insert_header("Content-Length", "0")?;
    if !session.as_downstream_mut().is_body_empty() {
        session.as_downstream_mut().set_keepalive(None);
    }
    session
        .write_response_header(Box::new(response), true)
        .await
}

pub async fn apply(rules: &[Rule], session: &mut Session, https: bool) -> Result<bool> {
    let uri = &session.req_header().uri;
    let Some(rule) = best(rules, uri.path(), https) else {
        return Ok(false);
    };
    let to = rule.destination(uri.path(), uri.query());
    if to.starts_with("//") || to.contains('\\') {
        crate::headers::error(session, 400).await?;
        return Ok(true);
    }
    if let Some(status) = rule.status {
        let mut response = ResponseHeader::build(status, Some(2))?;
        response.insert_header("Location", to)?;
        response.insert_header("Content-Length", "0")?;
        session
            .write_response_header(Box::new(response), true)
            .await?;
        return Ok(true);
    }
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(
        to.parse()
            .map_err(|e| Error::because(HTTPStatus(400), "invalid rewritten path", e))?,
    );
    session.req_header_mut().set_uri(
        http::Uri::from_parts(parts)
            .map_err(|e| Error::because(HTTPStatus(400), "invalid URI", e))?,
    );
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_redirect_cycles_and_preserve_queries() {
        let parse = |s: &str| Rule::parse(&s.split_whitespace().collect::<Vec<_>>()).unwrap();
        assert!(validate(&[parse("redirect /a -> /b"), parse("redirect /b -> /a")]).is_err());
        assert!(validate(&[parse("redirect /a -> /a/new")]).is_err());
        assert!(
            validate(&[
                parse("redirect / -> /new"),
                parse("redirect /new -> https://www.example.test")
            ])
            .is_err()
        );
        assert!(Rule::parse(&["redirect", "/old", "->", "/a/%2e./old"]).is_err());
        let target = parse("rewrite /v1 -> /api");
        assert_eq!(
            target.destination("/v1/items", Some("k=%23")),
            "/api/items?k=%23"
        );
        let routes = [parse("redirect / -> https://www.example.test")];
        assert!(best(&routes, "/page", true).is_none());
        assert_eq!(
            best(&routes, "/page", false)
                .unwrap()
                .destination("/page", None),
            "https://www.example.test/page"
        );
    }
}
