mod access_log;
mod acme;
mod admin;
mod admission;
mod auth;
mod config;
mod content;
mod control;
mod expand;
mod headers;
mod http3;
mod listeners;
mod metrics;
mod migrate;
mod policy;
mod pool;
mod resilience;
mod rules;
mod runtime;
mod static_files;
mod stream;
mod tls;

use std::env;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use pingora::prelude::*;
use pingora::proxy::FailToProxy;

use config::{Config, Target};
use pool::Upstream;
// Publish a complete generation at once. Readers keep their original snapshot
// for the entire exchange without contending on a watch channel's shared lock.
type Active = Arc<arc_swap::ArcSwap<Config>>;

struct Plainroute {
    config: Active,
}

struct RequestContext {
    config: Arc<Config>,
    https: bool,
    site: Option<Arc<config::VirtualHost>>,
    upstream: Option<pool::Selection>,
    content: content::Exchange,
    used: usize,
    protected: bool,
    started: Instant,
    admission: admission::Request,
    id: Option<http::HeaderValue>,
}

impl RequestContext {
    fn body_limit(&self) -> Option<usize> {
        self.site
            .as_ref()
            .and_then(|s| s.body)
            .unwrap_or(self.config.policy.max_body)
    }

    fn selected(&self) -> Result<&Upstream> {
        self.upstream
            .as_deref()
            .ok_or_else(|| Error::explain(InternalError, "missing upstream"))
    }
}

#[async_trait]
impl ProxyHttp for Plainroute {
    type CTX = RequestContext;

    // Compression is negotiated by the content filters below.
    fn init_downstream_modules(&self, modules: &mut pingora::modules::http::HttpModules) {
        modules.add_module(Box::new(headers::Builder));
    }

    fn new_ctx(&self) -> Self::CTX {
        RequestContext {
            config: self.config.load_full(),
            https: false,
            site: None,
            upstream: None,
            content: Default::default(),
            used: 0,
            protected: false,
            started: Instant::now(),
            admission: Default::default(),
            id: None,
        }
    }

    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        let mut peer = ctx.selected()?.peer();
        peer.options.connection_timeout = Some(
            ctx.site
                .as_ref()
                .and_then(|s| s.connect)
                .unwrap_or(ctx.config.connect_timeout),
        );
        peer.options.read_timeout = Some(
            ctx.site
                .as_ref()
                .and_then(|s| s.read)
                .unwrap_or(ctx.config.read_timeout),
        );
        peer.options.write_timeout = Some(
            ctx.site
                .as_ref()
                .and_then(|s| s.write)
                .unwrap_or(ctx.config.write_timeout),
        );
        Ok(Box::new(peer))
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        if ctx.config.logging.request_id() {
            ctx.id = Some(headers::identify(session)?);
        }
        // A keep-alive connection may predate a listener configuration change.
        ctx.https = session
            .as_downstream()
            .digest()
            .is_some_and(|d| d.ssl_digest.is_some());
        if !ctx.https
            && ctx
                .config
                .listeners
                .requires_tls(session.server_addr().and_then(|a| a.as_inet()))
        {
            session.as_downstream_mut().set_keepalive(None);
            crate::headers::error(session, 400).await?;
            return Ok(true);
        }
        let req = session.req_header();
        let mut hosts = req.headers.get_all(http::header::HOST).iter();
        let host = hosts.next();
        if hosts.next().is_some()
            || req
                .uri
                .authority()
                .zip(host)
                .is_some_and(|(authority, host)| {
                    !host
                        .as_bytes()
                        .eq_ignore_ascii_case(authority.as_str().as_bytes())
                })
        {
            crate::headers::error(session, 400).await?;
            return Ok(true);
        }
        let mut matched = None;
        if !ctx.config.sites.is_empty() {
            let input = headers::authority(req);
            let host = match input.parse::<http::uri::Authority>() {
                Ok(a)
                    if !input.contains('@')
                        && (a.host().len() == input.len() || a.port_u16().is_some()) =>
                {
                    a
                }
                _ => {
                    crate::headers::error(session, 400).await?;
                    return Ok(true);
                }
            };
            let name = host.host().strip_suffix('.').unwrap_or(host.host());
            if name.is_empty() || name.ends_with('.') {
                crate::headers::error(session, 400).await?;
                return Ok(true);
            }
            if let Some((canonical, site)) = ctx.config.site(name) {
                ctx.site = Some(site.clone());
                site.headers.install(session);
                if !site.allows(
                    session
                        .server_addr()
                        .and_then(|a| a.as_inet())
                        .map(|a| a.ip()),
                    ctx.https,
                ) {
                    crate::headers::error(session, 404).await?;
                    return Ok(true);
                }
                matched = Some(canonical);
            }
        }
        if let Some(status) = ctx.config.policy.reject(
            session,
            ctx.body_limit(),
            ctx.site.as_ref().map(|s| &s.policy),
            &mut ctx.admission,
        ) {
            session.as_downstream_mut().set_keepalive(None);
            crate::headers::error(session, status).await?;
            return Ok(true);
        }
        let path = session.req_header().uri.path();
        if ctx.config.health_path.as_deref() == Some(path)
            || ctx.config.ready_path.as_deref() == Some(path)
        {
            let ok = ctx.config.health_path.as_deref() == Some(path)
                || ctx
                    .config
                    .pools
                    .values()
                    .all(|pool| pool.healthy_servers() > 0);
            metrics::probe(session, ok).await?;
            return Ok(true);
        }
        if !ctx.https
            && let Some((code, port)) = ctx.site.as_ref().and_then(|site| site.redirect)
        {
            let name = matched.expect("redirect requires a named site");
            rules::upgrade(session, name, code, port).await?;
            return Ok(true);
        }
        if let Some(auth) = ctx.site.as_ref().and_then(|s| s.auth.as_ref()) {
            ctx.protected = true;
            if auth.reject(session, ctx.https).await? {
                return Ok(true);
            }
        }
        let rules = ctx.site.as_ref().map_or(&ctx.config.rules, |s| &s.rules);
        if !rules.is_empty() && rules::apply(rules, session, ctx.https).await? {
            return Ok(true);
        }
        if ctx
            .config
            .metrics_path
            .as_ref()
            .is_some_and(|p| p == session.req_header().uri.path())
        {
            ctx.config.metrics.serve(&ctx.config, session).await?;
            return Ok(true);
        }
        let host = matched.unwrap_or_else(|| headers::authority(session.req_header()));
        let path = session.req_header().uri.path();
        // A static root decodes file names and an application may normalize
        // its own paths. Keep ambiguous aliases away from an unguarded fallback.
        if ctx.site.as_ref().is_some_and(|s| s.route_auth) && !auth::canonical_path(path) {
            crate::headers::error(session, 400).await?;
            return Ok(true);
        }
        let Some(index) = ctx
            .config
            .select_route(host, path, Some(session.req_header()))
        else {
            crate::headers::error(session, 404).await?;
            return Ok(true);
        };
        let route = &ctx.config.routes[index];
        let conditions = route.conditions.as_ref();
        if let Some(auth) = conditions.and_then(|c| c.auth.as_ref()) {
            ctx.protected = true;
            if auth.reject(session, ctx.https).await? {
                return Ok(true);
            }
        }
        match &route.target {
            Target::Static(site) => {
                let bypass;
                let content =
                    if ctx.protected || conditions.is_some_and(|r| r.conditional() || r.regex()) {
                        bypass = content::Content::default();
                        &bypass
                    } else {
                        &ctx.config.content
                    };
                site.serve(session, &route.path_prefix, content, ctx.https)
                    .await?;
                return Ok(true);
            }
            // Pin the peer and Host for the entire request, including connection reuse.
            Target::Proxy(pool) => {
                if ctx.config.content.enabled()
                    && ctx
                        .content
                        .proxy_variant(
                            session,
                            &ctx.config.content,
                            ctx.https,
                            index + 1,
                            conditions.and_then(|r| r.ttl),
                            !ctx.protected,
                        )
                        .await?
                {
                    return Ok(true);
                }
                ctx.upstream = pool.select();
            }
        }
        if ctx.upstream.is_none() {
            if ctx.content.stale(session, &ctx.config.content).await? {
                return Ok(true);
            }
            crate::headers::error(session, 503).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        upstream_request.insert_header("Host", ctx.selected()?.host_header.clone())?;
        upstream_request.remove_header("Forwarded");
        upstream_request.remove_header("X-Real-IP");
        let forwarded_headers: Vec<_> = upstream_request
            .headers
            .keys()
            .filter(|name| name.as_str().starts_with("x-forwarded-"))
            .cloned()
            .collect();
        for name in forwarded_headers {
            upstream_request.remove_header(name.as_str());
        }
        if let Some(host) = session.req_header().headers.get("host") {
            upstream_request.insert_header("X-Forwarded-Host", host.clone())?;
        } else if let Some(host) = session.req_header().uri.authority() {
            upstream_request.insert_header("X-Forwarded-Host", host.as_str())?;
        }
        if let Some(client_ip) = ctx.admission.client {
            let ip = headers::ip_value(client_ip);
            if ctx.site.is_some() || ctx.config.policy.real_ip_enabled() {
                upstream_request.insert_header("X-Real-IP", ip.clone())?;
            }
            upstream_request.insert_header("X-Forwarded-For", ip)?;
        }
        upstream_request.insert_header(
            "X-Forwarded-Proto",
            if ctx.https { "https" } else { "http" },
        )?;
        if ctx.protected {
            upstream_request.remove_header("Authorization");
        }
        if let Some(site) = &ctx.site {
            site.headers.upstream(upstream_request, session)?;
        }
        if let Some(id) = &ctx.id {
            upstream_request.insert_header("X-Request-ID", id.clone())?;
        }
        Ok(())
    }

    async fn request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        _end: bool,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        if session.response_written().is_some_and(|r| r.status == 101) {
            return Ok(());
        }
        policy::Policy::check_chunk(
            ctx.body_limit(),
            &mut ctx.used,
            body.as_ref().map_or(0, bytes::Bytes::len),
        )
    }
    async fn response_filter(
        &self,
        session: &mut Session,
        resp: &mut pingora::http::ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        ctx.content.header_async(resp).await?;
        http3::advertise(&ctx.config.content, session, resp)
    }
    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end: bool,
        ctx: &mut Self::CTX,
    ) -> Result<Option<std::time::Duration>> {
        ctx.content.body(body, end)?;
        Ok(None)
    }
    async fn logging(&self, session: &mut Session, error: Option<&Error>, ctx: &mut Self::CTX) {
        ctx.content.finish(error.is_none());
        let host = session
            .req_header()
            .headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .or_else(|| session.req_header().uri.authority().map(|a| a.as_str()))
            .unwrap_or("-");
        let path = session.req_header().uri.path();
        let status = session
            .as_downstream()
            .response_written()
            .map(|header| header.status.as_u16())
            .unwrap_or(0);
        if let Some(upstream) = &mut ctx.upstream {
            upstream.finish(status, error);
        }
        let elapsed = ctx.started.elapsed();
        if ctx.config.metrics_path.is_some() || ctx.config.admin.is_some() {
            ctx.config.metrics.record(status, elapsed);
            if let Some(m) = ctx.site.as_ref().and_then(|s| s.metrics.as_ref()) {
                m.record(status, elapsed);
            }
        }
        let failed = error.is_some() || status >= 400 || status == 0;
        let error = error.map(|value| value.etype().as_str()).unwrap_or("-");
        ctx.config
            .logging
            .emit(
                ctx.site.as_ref().map(|s| &s.logs),
                access_log::Event {
                    method: session.req_header().method.as_str(),
                    host,
                    path,
                    status,
                    elapsed,
                    error,
                    site: ctx.site.as_ref().map_or("-", |s| s.name.as_str()),
                    upstream: ctx.upstream.as_ref().map(|s| s.addr),
                    client: ctx.admission.client.or_else(|| {
                        session
                            .client_addr()
                            .and_then(|a| a.as_inet())
                            .map(|a| a.ip().to_canonical())
                    }),
                    id: ctx.id.as_ref().and_then(|v| v.to_str().ok()),
                    real: ctx.config.policy.real_ip_enabled(),
                },
                failed,
            )
            .await;
    }

    fn fail_to_connect(
        &self,
        session: &mut Session,
        _peer: &HttpPeer,
        ctx: &mut Self::CTX,
        mut e: Box<Error>,
    ) -> Box<Error> {
        let retry = ctx
            .upstream
            .as_mut()
            .is_some_and(|s| s.connect_failed(session, &e));
        e.set_retry(retry);
        e
    }

    fn error_while_proxy(
        &self,
        _peer: &HttpPeer,
        _session: &mut Session,
        mut e: Box<Error>,
        _ctx: &mut Self::CTX,
        _reused: bool,
    ) -> Box<Error> {
        // After connecting we cannot establish whether the origin processed the request.
        e.set_retry(false);
        e
    }

    async fn fail_to_proxy(
        &self,
        session: &mut Session,
        error: &Error,
        ctx: &mut Self::CTX,
    ) -> FailToProxy {
        if session
            .as_downstream()
            .response_written()
            .is_some_and(|header| {
                !header.status.is_informational() || header.status.as_u16() == 101
            })
        {
            return FailToProxy {
                error_code: 0,
                can_reuse_downstream: false,
            };
        }
        let status = proxy_error_status(error);
        if matches!(error.esource(), ErrorSource::Upstream)
            && matches!(status, 500 | 502 | 503 | 504)
        {
            match ctx.content.stale(session, &ctx.config.content).await {
                Ok(true) => {
                    return FailToProxy {
                        error_code: 200,
                        can_reuse_downstream: false,
                    };
                }
                Err(_) => {
                    return FailToProxy {
                        error_code: 0,
                        can_reuse_downstream: false,
                    };
                }
                Ok(false) => {}
            }
        }
        if status != 0
            && let Err(write_error) = crate::headers::error(session, status).await
        {
            eprintln!("plainroute: failed to send error response: {write_error}");
        }
        FailToProxy {
            error_code: status,
            can_reuse_downstream: false,
        }
    }
}

fn proxy_error_status(error: &Error) -> u16 {
    if let HTTPStatus(status) = error.etype() {
        return *status;
    }
    match error.esource() {
        ErrorSource::Upstream => match error.etype() {
            ConnectTimedout | ReadTimedout | WriteTimedout => 504,
            _ => 502,
        },
        ErrorSource::Downstream => match error.etype() {
            WriteError | ReadError | ConnectionClosed => 0,
            _ => 400,
        },
        ErrorSource::Internal | ErrorSource::Unset => 500,
    }
}

fn main() {
    if let Err(message) = run() {
        eprintln!("plainroute: {message}");
        process::exit(1);
    }
}

fn run() -> std::result::Result<(), String> {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "run".to_owned());
    if command == "migrate" {
        return migrate::run(args);
    }
    let path = PathBuf::from(args.next().unwrap_or_else(|| "plainroute.conf".to_owned()));
    if args.next().is_some()
        || !matches!(
            command.as_str(),
            "check" | "run" | "reload" | "stop" | "upgrade"
        )
    {
        return Err("usage: plainroute [check|run|reload|stop|upgrade] [config-file] or plainroute migrate nginx <file-or-directory> [--check|--draft]".to_owned());
    }

    // Resolve the parent, not the file. Editors can replace the file or a symlink.
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path = parent
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", parent.display()))?
        .join(path.file_name().ok_or("expected a configuration file")?);
    if command == "check" {
        let config = read_config(&path)?.load(&path, None)?;
        println!("configuration OK: {} route(s)", config.routes.len());
        return Ok(());
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start runtime: {e}"))?;
    let result = if matches!(command.as_str(), "run" | "upgrade") {
        let input = read_config(&path)?;
        let config = input.load(&path, None)?;
        runtime.block_on(runtime::serve(path, input, config, command == "upgrade"))
    } else {
        runtime.block_on(control::send(&path, &command))
    };
    // A DNS lookup from a cancelled reload must not hold up process exit.
    runtime.shutdown_background();
    result
}

fn read_config(path: &Path) -> std::result::Result<expand::Expanded, String> {
    expand::read(path).map_err(|error| error.to_string())
}
