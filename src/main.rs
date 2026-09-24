mod config;

use std::env;
use std::fs;
use std::process;

use async_trait::async_trait;
use pingora::prelude::*;

use config::Config;

struct Plainroute {
    config: Config,
}

#[async_trait]
impl ProxyHttp for Plainroute {
    type CTX = Option<usize>;

    fn new_ctx(&self) -> Self::CTX {
        None
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        let host = session
            .req_header()
            .headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let path = session.req_header().uri.path();
        *ctx = self.config.find_route(host, path);
        if ctx.is_none() {
            session.respond_error(404).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        let route = &self.config.routes[ctx.expect("route selected in request_filter")];
        Ok(Box::new(HttpPeer::new(
            route.upstream_addr,
            false,
            String::new(),
        )))
    }

    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        let route = &self.config.routes[ctx.expect("route selected in request_filter")];
        upstream_request.insert_header("Host", route.upstream_host.as_str())?;
        Ok(())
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
