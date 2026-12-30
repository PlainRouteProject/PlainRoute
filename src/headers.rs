//! Site header rules use literal names and values. Protocol framing and client
//! identity remain under the control of the proxy.
use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::modules::http::{HttpModule, HttpModuleBuilder, Module};
use pingora::proxy::Session;
use std::any::Any;
use std::sync::Arc;

#[derive(Debug)]
struct Edit {
    name: HeaderName,
    value: Option<HeaderValue>,
}

#[derive(Debug, Default)]
pub enum Host {
    #[default]
    Upstream,
    Authority,
    Name,
}

#[derive(Debug, Default)]
pub struct Headers {
    pub preserve: Host,
    request: Vec<Edit>,
    response: Arc<Vec<Edit>>,
    policy: ContentPolicy,
}

impl Headers {
    pub fn parse(&mut self, parts: &[&str]) -> Result<(), &'static str> {
        let [kind, name, values @ ..] = parts else {
            return Err("expected header name and value");
        };
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| "invalid header name")?;
        let request = *kind == "request_header";
        if matches!(
            name.as_str(),
            "host"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "content-length"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "http2-settings"
                | "content-encoding"
                | "alt-svc"
        ) || name.as_str().starts_with("sec-websocket-")
            || (request
                && (matches!(name.as_str(), "forwarded" | "x-real-ip" | "accept-encoding")
                    || name.as_str().starts_with("x-forwarded-")))
        {
            return Err("protocol or forwarding header is controlled by Plainroute");
        }
        let value = match values {
            [] => return Err("expected a value or - to remove a header"),
            ["-"] => None,
            _ => {
                Some(HeaderValue::from_str(&values.join(" ")).map_err(|_| "invalid header value")?)
            }
        };
        let list = if request {
            &mut self.request
        } else {
            Arc::get_mut(&mut self.response).expect("configuration not shared while parsing")
        };
        if list.iter().any(|e| e.name == name) {
            return Err("duplicate header rule");
        }
        // The content filters run before literal edits are visible on the
        // wire. Account for fields that change reuse or transformation.
        if request {
            self.policy.edited_request = true;
        } else if matches!(
            name.as_str(),
            "cache-control" | "vary" | "set-cookie" | "expires" | "pragma"
        ) {
            self.policy.edited_response_cache = true;
        }
        let no_transform = name == "cache-control"
            && value.as_ref().is_some_and(|v| {
                v.to_str().map_or(true, |v| {
                    v.split(',')
                        .any(|part| part.trim().eq_ignore_ascii_case("no-transform"))
                })
            });
        if value.is_some()
            && (no_transform
                || (request
                    && matches!(
                        name.as_str(),
                        "authorization" | "proxy-authorization" | "cookie"
                    )))
        {
            self.policy.skip_proxy_compression = true;
        }
        if !request && (no_transform || name == "vary" || (value.is_some() && name == "set-cookie"))
        {
            self.policy.skip_response_compression = true;
        }
        list.push(Edit { name, value });
        Ok(())
    }

    pub fn upstream(&self, req: &mut RequestHeader, session: &Session) -> pingora::Result<()> {
        let original = authority(session.req_header());
        match self.preserve {
            Host::Upstream => {}
            Host::Authority => req.insert_header("Host", original)?,
            Host::Name => {
                let name = original
                    .parse::<http::uri::Authority>()
                    .map_err(|e| {
                        pingora::Error::because(
                            pingora::ErrorType::HTTPStatus(400),
                            "invalid authority",
                            e,
                        )
                    })?
                    .host()
                    .trim_end_matches('.')
                    .to_ascii_lowercase();
                req.insert_header("Host", name.clone())?;
                req.insert_header("X-Forwarded-Host", name)?;
            }
        }
        if let Some(port) = local_port(session) {
            req.insert_header("X-Forwarded-Port", port.to_string())?;
        }
        for e in &self.request {
            match &e.value {
                Some(v) => req.insert_header(&e.name, v.clone())?,
                None => {
                    req.remove_header(&e.name);
                }
            }
        }
        Ok(())
    }

    pub fn install(&self, session: &mut Session) {
        if !self.request.is_empty() || !self.response.is_empty() {
            let module = session
                .downstream_modules_ctx
                .get_mut::<ResponseEdits>()
                .expect("response module registered");
            module.edits = Some(self.response.clone());
            module.policy = self.policy;
        }
    }
}

// Include the same port in the cache key and in upstream-generated links.
pub fn local_port(session: &Session) -> Option<u16> {
    session
        .server_addr()
        .and_then(|a| a.as_inet())
        .map(|a| a.port())
}

pub fn authority(req: &RequestHeader) -> &str {
    req.headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri.authority().map(|a| a.as_str()))
        .unwrap_or("")
}

// A downstream module also covers cache hits, static files and local redirects.
pub struct Builder;
#[derive(Default)]
struct ResponseEdits {
    request_id: Option<http::HeaderValue>,
    edits: Option<Arc<Vec<Edit>>>,
    policy: ContentPolicy,
}

#[derive(Clone, Copy, Debug, Default)]
struct ContentPolicy {
    edited_request: bool,
    edited_response_cache: bool,
    skip_proxy_compression: bool,
    skip_response_compression: bool,
}

pub fn content_filters(session: &Session, local: bool) -> (bool, bool) {
    let policy = session
        .downstream_modules_ctx
        .get::<ResponseEdits>()
        .map(|m| m.policy)
        .unwrap_or_default();
    let cache = !policy.edited_response_cache && (local || !policy.edited_request);
    let compress = !policy.skip_response_compression && (local || !policy.skip_proxy_compression);
    (cache, compress)
}

impl HttpModuleBuilder for Builder {
    fn init(&self) -> Module {
        Box::<ResponseEdits>::default()
    }
}

#[async_trait]
impl HttpModule for ResponseEdits {
    async fn response_header_filter(
        &mut self,
        resp: &mut ResponseHeader,
        _end: bool,
    ) -> pingora::Result<()> {
        self.apply(resp)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl ResponseEdits {
    fn apply(&self, resp: &mut ResponseHeader) -> pingora::Result<()> {
        if let Some(edits) = &self.edits {
            for edit in edits.iter() {
                match &edit.value {
                    Some(value) => resp.insert_header(&edit.name, value.clone())?,
                    None => {
                        resp.remove_header(&edit.name);
                    }
                }
            }
        }
        if let Some(id) = &self.request_id {
            resp.insert_header("X-Request-ID", id.clone())?;
        }
        Ok(())
    }
}

// Pingora writes generated errors directly to the transport and skips the
// downstream module chain. Apply the same site policy before that write.
pub async fn error(session: &mut Session, status: u16) -> pingora::Result<()> {
    let mut response = pingora::protocols::http::ServerSession::generate_error(status);
    if let Some(edits) = session.downstream_modules_ctx.get_mut::<ResponseEdits>() {
        edits.apply(&mut response)?;
    }
    session
        .write_error_response(response, bytes::Bytes::new())
        .await
}

// Install this on the downstream response only. Cached entries must never carry
// another request's identifier, including responses produced locally.
pub fn identify(session: &mut Session) -> pingora::Result<http::HeaderValue> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| {
        pingora::Error::explain(
            pingora::ErrorType::InternalError,
            "cannot generate request ID",
        )
    })?;
    let id = http::HeaderValue::try_from(format!("{:032x}", u128::from_be_bytes(bytes)))
        .expect("hexadecimal header");
    session
        .downstream_modules_ctx
        .get_mut::<ResponseEdits>()
        .expect("response module registered")
        .request_id = Some(id.clone());
    Ok(id)
}

/// Reuse the formatted value across requests from a persistent connection.
/// One entry per worker, keyed by the resolved IP (which may change behind a proxy).
pub fn ip_value(ip: std::net::IpAddr) -> HeaderValue {
    thread_local! {
        static LAST: std::cell::RefCell<Option<(std::net::IpAddr,HeaderValue)>> = const {std::cell::RefCell::new(None)};
    }
    LAST.with_borrow_mut(|last| {
        if let Some((addr, value)) = last
            && *addr == ip
        {
            return value.clone();
        }
        let value = HeaderValue::try_from(ip.to_string()).expect("IP address is ASCII");
        *last = Some((ip, value.clone()));
        value
    })
}
