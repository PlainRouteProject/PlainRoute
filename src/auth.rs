//! Authentication is evaluated on every request before content lookup.
mod basic;
mod jwt;

use std::path::Path;
use std::time::Duration;

use http::HeaderValue;
use pingora::{http::ResponseHeader, proxy::Session};
use reqwest::{Client, Url};

pub fn canonical_path(path: &str) -> bool {
    // Preserve UTF-8 percent escapes and spaces in file names while rejecting
    // encoded ASCII aliases, separators and dot segments.
    if path.contains(['\\', ';']) || path.contains("//") {
        return false;
    }
    path.split('/').all(|segment| {
        if matches!(segment, "." | "..") || segment.ends_with(['.', ' ']) {
            return false;
        }
        let mut parts = segment.split('%');
        parts.next();
        parts.all(|tail| {
            tail.get(..2)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .is_some_and(|v| v >= 128 || v == b' ')
        }) && !segment.ends_with("%20")
    })
}

#[derive(Debug)]
pub struct Auth(Guard);

// Never include endpoint URLs, password hashes, or user data in diagnostics.
enum Guard {
    Basic(basic::Users),
    Jwt(Box<jwt::Verifier>),
    Forward(Endpoint),
}

impl std::fmt::Debug for Guard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Basic(_) => "basic",
            Self::Jwt(_) => "jwt",
            Self::Forward(_) => "forward",
        })
    }
}

enum Denied {
    Challenge(HeaderValue),
    Forbidden,
    Unavailable,
}

type Decision = Result<(), Denied>;

struct Endpoint {
    url: Url,
    client: Client,
}

impl Endpoint {
    fn new(raw: &str) -> Result<Self, String> {
        let url = Url::parse(raw).map_err(|_| "invalid authentication URL")?;
        let local = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if !(url.scheme() == "https" || url.scheme() == "http" && local)
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.port() == Some(0)
        {
            return Err(
                "use HTTPS or loopback HTTP without userinfo or a fragment for auth".into(),
            );
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(3))
            .connect_timeout(Duration::from_secs(2))
            .pool_max_idle_per_host(8)
            .build()
            .map_err(|_| "cannot create auth client")?;
        Ok(Self { url, client })
    }

    async fn forward(&self, req: &pingora::http::RequestHeader, https: bool) -> Decision {
        let mut check = self
            .client
            .get(self.url.clone())
            .header("X-Forwarded-Method", req.method.as_str())
            .header("X-Forwarded-Host", crate::headers::authority(req))
            .header("X-Forwarded-Proto", if https { "https" } else { "http" })
            .header(
                "X-Forwarded-Uri",
                req.uri.path_and_query().map_or("/", |v| v.as_str()),
            );
        for name in ["authorization", "cookie"] {
            for value in req.headers.get_all(name).iter() {
                let mut value = value.clone();
                value.set_sensitive(true);
                check = check.header(name, value);
            }
        }
        let resp = check.send().await.map_err(|_| Denied::Unavailable)?;
        match resp.status().as_u16() {
            200..=299 => Ok(()),
            401 => Err(Denied::Challenge(
                resp.headers()
                    .get("www-authenticate")
                    .cloned()
                    .unwrap_or_else(|| HeaderValue::from_static("Bearer")),
            )),
            403 => Err(Denied::Forbidden),
            _ => Err(Denied::Unavailable),
        }
    }
}

fn credentials<'a>(value: Option<&'a HeaderValue>, scheme: &str) -> Option<&'a str> {
    let (kind, encoded) = value?.to_str().ok()?.split_once(' ')?;
    let encoded = encoded.trim_start_matches(' ');
    (kind.eq_ignore_ascii_case(scheme) && !encoded.is_empty() && encoded.len() <= 16384)
        .then_some(encoded)
}

impl Auth {
    pub fn parse(parts: &[&str], dir: &Path) -> Result<Self, String> {
        let guard = match parts {
            ["auth", "basic", file] => Guard::Basic(basic::Users::load(&dir.join(file))?),
            [
                "auth",
                "jwt",
                source,
                "issuer",
                issuer,
                "audience",
                audience,
            ] => Guard::Jwt(Box::new(jwt::Verifier::new(source, dir, issuer, audience)?)),
            ["auth", "forward", url] => Guard::Forward(Endpoint::new(url)?),
            _ => {
                return Err(concat!(
                    "expected auth basic <file>, auth jwt <jwks> issuer <iss> audience <aud>, ",
                    "or auth forward <url>"
                )
                .into());
            }
        };
        Ok(Self(guard))
    }

    async fn verify(&self, req: &pingora::http::RequestHeader, https: bool) -> Decision {
        let mut values = req.headers.get_all("authorization").iter();
        let value = values.next();
        if values.next().is_some() {
            return Err(Denied::Forbidden);
        }
        match &self.0 {
            Guard::Basic(users) => users.verify(credentials(value, "Basic")).await,
            Guard::Jwt(verifier) => verifier.verify(credentials(value, "Bearer")).await,
            Guard::Forward(endpoint) => endpoint.forward(req, https).await,
        }
    }

    pub async fn reject(&self, session: &mut Session, https: bool) -> pingora::Result<bool> {
        let Err(reason) = self.verify(session.req_header(), https).await else {
            return Ok(false);
        };
        let (code, challenge) = match reason {
            Denied::Challenge(header) => (401, Some(header)),
            Denied::Forbidden => (403, None),
            Denied::Unavailable => (503, None),
        };
        let mut response = ResponseHeader::build(code, Some(3))?;
        response.insert_header("Content-Length", "0")?;
        response.insert_header("Cache-Control", "no-store")?;
        if let Some(header) = challenge {
            response.insert_header("WWW-Authenticate", header)?;
        }
        if !session.as_downstream_mut().is_body_empty() {
            session.as_downstream_mut().set_keepalive(None);
        }
        session
            .write_response_header(Box::new(response), true)
            .await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_insecure_or_incomplete_endpoint_configuration() {
        for value in [
            "auth forward http://auth.test/check",
            "auth forward https://password@auth.test/check",
            "auth forward ftp://127.0.0.1",
            "auth jwt https://id.test/keys issuer foo",
            "auth jwt http://id.test/keys issuer id audience api",
            "auth basic user pass",
        ] {
            assert!(
                Auth::parse(
                    &value.split_whitespace().collect::<Vec<_>>(),
                    Path::new(".")
                )
                .is_err()
            );
        }
    }
}
