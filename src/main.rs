mod config;

use std::env;
use std::fs;
use std::process;
use std::time::Instant;

use async_trait::async_trait;
use pingora::prelude::*;
use pingora::proxy::FailToProxy;

use config::Config;

struct Plainroute {
    config: Config,
}

struct RequestContext {
    route: Option<usize>,
    started: Instant,
}

#[async_trait]
impl ProxyHttp for Plainroute {
    type CTX = RequestContext;

    fn new_ctx(&self) -> Self::CTX {
        RequestContext {
            route: None,
            started: Instant::now(),
        }
    }

    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        let route = &self.config.routes[ctx.route.expect("route selected in request_filter")];
        let mut peer = HttpPeer::new(route.upstream_addr, false, String::new());
        peer.options.connection_timeout = Some(self.config.connect_timeout);
        peer.options.read_timeout = Some(self.config.read_timeout);
        peer.options.write_timeout = Some(self.config.write_timeout);
        Ok(Box::new(peer))
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        let host = session
            .req_header()
            .headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let path = session.req_header().uri.path();
        ctx.route = self.config.find_route(host, path);
        if ctx.route.is_none() {
            session.respond_error(404).await?;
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
        let route = &self.config.routes[ctx.route.expect("route selected in request_filter")];
        upstream_request.insert_header("Host", route.upstream_host.as_str())?;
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
        }
        if let Some(client_ip) = session
            .as_downstream()
            .client_addr()
            .and_then(|address| address.as_inet())
            .map(|address| address.ip().to_string())
        {
            upstream_request.insert_header("X-Forwarded-For", client_ip)?;
        }
        upstream_request.insert_header("X-Forwarded-Proto", "http")?;
        Ok(())
    }

    async fn logging(&self, session: &mut Session, error: Option<&Error>, ctx: &mut Self::CTX) {
        let host = session
            .req_header()
            .headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("-");
        let path = session.req_header().uri.path();
        let status = session
            .as_downstream()
            .response_written()
            .map(|header| header.status.as_u16())
            .unwrap_or(0);
        let upstream = ctx
            .route
            .map(|index| self.config.routes[index].upstream_addr.to_string())
            .unwrap_or_else(|| "-".to_owned());
        let error = error.map(|value| value.etype().as_str()).unwrap_or("-");
        println!(
            "access method={} host={host:?} path={path:?} status={status} upstream={upstream} duration_ms={} error={error}",
            session.req_header().method,
            ctx.started.elapsed().as_millis()
        );
    }

    async fn fail_to_proxy(
        &self,
        session: &mut Session,
        error: &Error,
        _ctx: &mut Self::CTX,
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
        if status != 0
            && let Err(write_error) = session.respond_error(status).await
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
    if command != "check" && command != "run" {
        return Err(usage());
    }
    let path = args.next().unwrap_or_else(|| "plainroute.conf".to_owned());
    if args.next().is_some() {
        return Err(usage());
    }

    let input =
        fs::read_to_string(&path).map_err(|error| format!("cannot read {path}: {error}"))?;
    let config = Config::parse(&input)?;
    if command == "check" {
        println!("configuration OK: {} route(s)", config.routes.len());
        return Ok(());
    }

    let listen = config.listen.to_string();
    let mut server = Server::new(None).map_err(|error| format!("cannot start server: {error}"))?;
    server.bootstrap();
    let mut proxy = http_proxy_service(&server.configuration, Plainroute { config });
    proxy.add_tcp(&listen);
    server.add_service(proxy);
    println!("plainroute listening on {listen}");
    server.run_forever();
}

fn usage() -> String {
    "usage: plainroute [check|run] [config-file]".to_owned()
}
