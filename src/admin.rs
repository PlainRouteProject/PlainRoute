//! Optional loopback-only administration plane, separate from HTTP routes.
use std::convert::Infallible;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use ring::digest::{self, SHA256};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::config::Config;

pub struct Settings {
    pub addr: SocketAddr,
    token: digest::Digest,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}
impl Settings {
    pub fn load(address: &str, file: &Path) -> Result<Self, String> {
        let addr = address
            .parse::<SocketAddr>()
            .map_err(|_| "invalid admin address")?;
        if !addr.ip().is_loopback() {
            return Err("admin requires a loopback address".into());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(file)
            .and_then(|f| f.take(259).read_to_end(&mut bytes))
            .map_err(|_| "cannot read admin token file")?;
        let key = bytes
            .strip_suffix(b"\r\n")
            .or_else(|| bytes.strip_suffix(b"\n"))
            .unwrap_or(&bytes);
        if !(32..=256).contains(&key.len()) || !key.iter().all(u8::is_ascii_graphic) {
            return Err("admin token must contain 32 to 256 visible ASCII characters".into());
        }
        Ok(Self {
            addr,
            token: digest::digest(&SHA256, key),
        })
    }
    fn authorized(&self, req: &Request<Incoming>) -> bool {
        let mut fields = req.headers().get_all("authorization").iter();
        let Some(key) = fields
            .next()
            .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        else {
            return false;
        };
        fields.next().is_none()
            && bool::from(
                self.token
                    .as_ref()
                    .ct_eq(digest::digest(&SHA256, key).as_ref()),
            )
    }
}

type Reply = Response<Full<Bytes>>;
fn reply(status: u16, mime: &str, data: impl Into<Bytes>) -> Reply {
    Response::builder().status(status)
    .header("Content-Type",mime).header("Cache-Control","no-store")
    .header("X-Content-Type-Options","nosniff")
    .header("Content-Security-Policy","default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")
    .body(Full::new(data.into())).unwrap()
}
fn json_response(status: u16, data: Value) -> Reply {
    reply(status, "application/json", data.to_string())
}
fn error(status: u16, message: &str) -> Reply {
    json_response(status, json!({"error":message}))
}
struct Console {
    config: crate::Active,
    addr: SocketAddr,
    path: PathBuf,
    started: Instant,
    action: tokio::sync::Mutex<()>,
}
impl Console {
    fn same_origin(&self, req: &Request<Incoming>) -> bool {
        let headers = req.headers();
        let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        if headers.get_all("host").iter().count() != 1
            || (host != self.addr.to_string() && host != format!("localhost:{}", self.addr.port()))
        {
            return false;
        }
        let mut origins = headers.get_all("origin").iter();
        origins
            .next()
            .is_none_or(|v| v.as_bytes() == format!("http://{host}").as_bytes())
            && origins.next().is_none()
    }
    fn status(&self, config: &Config) -> Reply {
        let (requests, errors) = config.metrics.totals();
        let mut pools: Vec<_> = config.pools.iter().collect();
        pools.sort_unstable_by_key(|(name, _)| *name);
        let pools: Vec<_> = pools
            .into_iter()
            .map(|(name, pool)| {
                json!({
                    "name":name, "healthy":pool.healthy_servers(),"total":pool.total_servers()
                })
            })
            .collect();
        let listeners: Vec<_> = config
            .listeners
            .bound()
            .iter()
            .map(|(addr, secure)| format!("{}://{addr}", if *secure { "https" } else { "http" }))
            .collect();
        json_response(
            200,
            json!({
                "version":env!("CARGO_PKG_VERSION"),"uptime_seconds":self.started.elapsed().as_secs(),
                "generation":config.generation,"requests":requests,"errors":errors,
                "connections":config.policy.count(),"rss_bytes":crate::admission::resident_bytes(),
                "routes":config.routes.len(),"sites":config.sites.values().map(|s|&s.name).collect::<std::collections::HashSet<_>>().len(),"pools":pools,"listeners":listeners
            }),
        )
    }
    async fn handle(&self, req: Request<Incoming>) -> Reply {
        if !self.same_origin(&req) {
            return error(403, "Unexpected host or origin");
        }
        if req.uri().query().is_some()
            || req.uri().authority().is_some()
            || req.headers().contains_key("transfer-encoding")
            || req
                .headers()
                .get("content-length")
                .is_some_and(|v| v != "0")
        {
            return error(400, "Expected a local path without a query or body");
        }
        let path = req.uri().path();
        if req.method() == Method::GET {
            match path {
                "/" => {
                    return reply(
                        200,
                        "text/html; charset=utf-8",
                        include_str!("admin/index.html"),
                    );
                }
                "/panel.css" => return reply(200, "text/css", include_str!("admin/panel.css")),
                "/panel.js" => {
                    return reply(200, "text/javascript", include_str!("admin/panel.js"));
                }
                _ => {}
            }
        }
        let config = self.config.load_full();
        if !config.admin.as_ref().is_some_and(|s| s.authorized(&req)) {
            let mut denied = error(StatusCode::UNAUTHORIZED.as_u16(), "Invalid admin token");
            denied
                .headers_mut()
                .insert("www-authenticate", http::HeaderValue::from_static("Bearer"));
            return denied;
        }
        match path {
            "/api/status" if req.method() == Method::GET => return self.status(&config),
            "/api/reload" | "/api/cache/purge" if req.method() == Method::POST => {}
            "/api/status" | "/api/reload" | "/api/cache/purge" => {
                return error(405, "Method not allowed");
            }
            _ => return error(404, "Unknown endpoint"),
        }
        let Ok(_guard) = self.action.try_lock() else {
            return error(409, "An action is already running");
        };
        if path == "/api/reload" {
            if crate::control::request(&self.path, "reload").await.is_err() {
                return error(409, "Reload failed. Check the server logs.");
            }
        } else if !matches!(
            tokio::task::spawn_blocking(move || config.content.purge()).await,
            Ok(Ok(()))
        ) {
            return error(500, "Cache purge failed");
        }
        json_response(200, json!({"ok":true}))
    }
}

pub fn start(
    listener: Arc<TcpListener>,
    addr: SocketAddr,
    path: PathBuf,
    config: crate::Active,
) -> tokio::task::JoinHandle<()> {
    let console = Arc::new(Console {
        config,
        addr,
        path,
        started: Instant::now(),
        action: Default::default(),
    });
    tokio::spawn(async move {
        // Dropping the accept task cancels all in-progress admin sessions
        // before the old generation starts draining application traffic.
        let mut clients = JoinSet::new();
        loop {
            let incoming = tokio::select! {
                _=clients.join_next(), if !clients.is_empty()=>continue,
                incoming=listener.accept(), if clients.len()<32=>incoming,
            };
            let Ok((socket, _)) = incoming else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let console = Arc::clone(&console);
            clients.spawn(async move {
                let service = service_fn(move |req| {
                    let console = Arc::clone(&console);
                    async move { Ok::<_, Infallible>(console.handle(req).await) }
                });
                let connection = http1::Builder::new()
                    .keep_alive(false)
                    .max_buf_size(16384)
                    .serve_connection(TokioIo::new(socket), service);
                let _ = timeout(Duration::from_secs(35), connection).await;
            });
        }
    })
}
