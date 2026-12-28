//! Opt-in response processing shared by static files and upstream responses.
mod cache;
mod encoding;

use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use http::HeaderMap;
use pingora::http::ResponseHeader;
use pingora::prelude::*;

use cache::{Cache, Capture, FileVersion, Freshness, Key, Miss};
use encoding::{Coding, Encoder, Negotiation};

#[derive(Debug, Default)]
pub struct Content {
    pub h3_bound: std::sync::OnceLock<std::collections::HashSet<std::net::SocketAddr>>,
    choices: Vec<Coding>,
    cache: Option<Arc<Cache>>,
}

impl Content {
    pub fn configure(&mut self, parts: &[&str]) -> Result<(), String> {
        match parts {
            ["compress", ..] if !self.choices.is_empty() => {
                return Err("duplicate compress directive".into());
            }
            ["compress", choices @ ..] if !choices.is_empty() => {
                for name in choices {
                    let coding = Coding::parse(name).ok_or("compress expects gzip or brotli")?;
                    if self.choices.contains(&coding) {
                        return Err(format!("duplicate compress format {name}"));
                    }
                    self.choices.push(coding);
                }
            }
            ["cache", ..] if self.cache.is_some() => return Err("duplicate cache directive".into()),
            ["cache", value] => {
                let ttl = crate::config::parse_duration(value, "cache")?;
                self.cache = Some(Arc::new(Cache::new(ttl)));
            }
            ["cache", ..] => return Err("expected cache <duration>".into()),
            _ => return Err("expected compress gzip or compress brotli gzip".into()),
        }
        Ok(())
    }

    fn enabled(&self) -> bool {
        self.cache.is_some() || !self.choices.is_empty()
    }
}

// Most requests need no extra storage. Allocate encoder state and cache
// metadata only when a configured feature is applicable to this exchange.
#[derive(Default)]
pub struct Exchange(Option<Box<State>>);

#[derive(Default)]
struct State {
    negotiation: Negotiation,
    miss: Option<Miss>,
    capture: Option<Capture>,
    invalidate: Option<Arc<Cache>>,
    encoder: Option<Encoder>,
    remaining: u64,
    local: bool,
}

fn streaming(headers: &HeaderMap) -> bool {
    if [
        "upgrade",
        "range",
        "content-range",
        "trailer",
        "transfer-encoding",
    ]
    .iter()
    .any(|name| headers.contains_key(*name))
    {
        return true;
    }
    headers.get("content-type").is_some_and(|v| {
        let mime = v.to_str().unwrap_or("").trim().to_ascii_lowercase();
        mime.starts_with("application/grpc") || mime.starts_with("text/event-stream")
    })
}

impl Exchange {
    pub async fn proxy(
        &mut self,
        session: &mut Session,
        config: &Content,
        https: bool,
    ) -> Result<bool> {
        if !config.enabled() {
            return Ok(false);
        }
        let method = &session.req_header().method;
        if !method.is_safe() {
            if let Some(cache) = &config.cache {
                self.0 = Some(Box::new(State {
                    invalidate: Some(cache.clone()),
                    ..Default::default()
                }));
            }
            return Ok(false);
        }
        if !matches!(method.as_str(), "GET" | "HEAD") {
            return Ok(false);
        }
        let cache_only = config.cache.is_some()
            && cache::directive(&session.req_header().headers, "only-if-cached");
        if self.prepare(session, config, https, false, None).await? {
            return Ok(true);
        }
        if cache_only {
            if !session.as_downstream_mut().is_body_empty() {
                session.as_downstream_mut().set_keepalive(None);
            }
            crate::headers::error(session, 504).await?;
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn file(
        &mut self,
        session: &mut Session,
        config: &Content,
        https: bool,
        mtime: Option<SystemTime>,
        length: u64,
        index: Option<usize>,
    ) -> Result<bool> {
        if !config.enabled() {
            return Ok(false);
        }
        let file = mtime.map(|mtime| FileVersion {
            mtime,
            length,
            index,
        });
        self.prepare(session, config, https, true, file).await
    }

    async fn prepare(
        &mut self,
        session: &mut Session,
        config: &Content,
        https: bool,
        local: bool,
        file: Option<FileVersion>,
    ) -> Result<bool> {
        if !session.as_downstream_mut().is_body_empty() {
            return Ok(false);
        }
        let req = session.req_header();
        if streaming(&req.headers) || (!local && cache::sensitive(&req.headers)) {
            return Ok(false);
        }
        let head = req.method == "HEAD";
        let (allow_cache, compress) = crate::headers::content_filters(session, local);
        let negotiation = if compress {
            Negotiation::new(&req.headers, req.version, head, &config.choices)
        } else {
            Negotiation::default()
        };
        let mut miss = None;
        if !head
            && allow_cache
            && (!local || file.is_some())
            && let Some(cache) = &config.cache
            && let Some(key) = Key::new(req, https, crate::headers::local_port(session), file)
        {
            let bypass = req.headers.contains_key("pragma")
                || req
                    .headers
                    .get_all("cache-control")
                    .iter()
                    .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"only-if-cached"));
            if bypass {
                if !cache::directive(&req.headers, "no-store") {
                    cache.discard(&key);
                }
            } else {
                miss = cache.lookup(key, session, config).await?;
                if miss.is_none() {
                    return Ok(true);
                }
            }
        }
        self.0 = Some(Box::new(State {
            negotiation,
            miss,
            local,
            ..Default::default()
        }));
        Ok(false)
    }

    pub fn header(&mut self, response: &mut ResponseHeader) -> Result<()> {
        let Some(state) = self.0.as_mut() else {
            return Ok(());
        };
        if let Some(cache) = &state.invalidate {
            if response.status.is_success() || response.status.is_redirection() {
                // Invalidate all variants on confirmed writes. A write to one
                // route can affect data returned through other routes.
                cache.clear();
            }
            return Ok(());
        }
        let headers = &response.headers;
        if response.status != 200
            || streaming(headers)
            || headers.contains_key("set-cookie")
            || cache::directive(headers, "private")
        {
            return Ok(());
        }
        // Keep unknown-length streams untouched. A complete representation
        // must have a verified size before we can publish it into the cache.
        let Some(len) = headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|n| *n > 0)
        else {
            return Ok(());
        };
        let candidate = state.miss.take().and_then(|miss| {
            let ttl = miss.cache.ttl;
            let fresh = if state.local {
                Freshness::file(ttl)
            } else {
                Freshness::upstream(headers, ttl)?
            };
            Some((miss, fresh))
        });
        state.remaining = len;
        state.encoder = state.negotiation.apply(response, len)?;
        if let Some((miss, fresh)) = candidate {
            state.capture = miss.capture(response, fresh, len);
        }
        Ok(())
    }

    pub fn body(&mut self, body: &mut Option<Bytes>, end: bool) -> Result<()> {
        let Some(state) = self.0.as_mut() else {
            return Ok(());
        };
        let data = body.as_deref().unwrap_or_default();
        if let Some(remaining) = state.remaining.checked_sub(data.len() as u64) {
            state.remaining = remaining;
        } else {
            state.capture = None;
        }
        if let Some(encoder) = state.encoder.take() {
            let (next, chunk) = encoder
                .chunk(data, end || state.remaining == 0)
                .map_err(|e| Error::because(InternalError, "compressing response", e))?;
            state.encoder = next;
            *body = (!chunk.is_empty()).then_some(chunk);
        }
        if let Some(capture) = &mut state.capture
            && !capture.append(body.as_deref().unwrap_or_default())
        {
            state.capture = None;
        }
        // Publish complete responses before the downstream sees the final
        // chunk. Waiting until logging would let an immediate follow-up miss.
        // With a separate stream-end event, logging still handles completion.
        if end {
            self.finish(true);
        }
        Ok(())
    }

    pub fn finish(&mut self, success: bool) {
        if let Some(mut state) = self.0.take()
            && success
            && state.remaining == 0
            && let Some(capture) = state.capture.take()
        {
            capture.commit();
        }
    }
}
