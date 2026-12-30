//! Terminate QUIC and feed a bounded, in-memory HTTP/2 connection into the
//! regular Pingora pipeline. No loopback port or trusted forwarding headers.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, Bytes};
use pingora::apps::HttpServerApp;
use pingora::http::ResponseHeader;
use pingora::protocols::http::{
    ServerSession,
    v2::{
        self,
        server::{self, H2Accept, HttpSession},
    },
};
use pingora::protocols::{Digest, SocketDigest, tls::SslDigest};
use pingora::proxy::{HttpProxy, Session, http_proxy};
use pingora::server::configuration::ServerConf;
use quinn::{Endpoint, ServerConfig, crypto::rustls::QuicServerConfig};
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::{Plainroute, admission::Ingress, config::Config, content::Content};

type Active = watch::Receiver<Arc<Config>>;
type Shutdown = watch::Receiver<bool>;
type Proxy = Arc<HttpProxy<Plainroute>>;
type StreamResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

pub fn advertise(
    content: &Content,
    session: &Session,
    response: &mut ResponseHeader,
) -> pingora::Result<()> {
    // An upstream's alternative service refers to the backend, never the edge.
    response.remove_header("alt-svc");
    if let Some(bound) = content.h3_bound.get()
        && !bound.is_empty()
        && let Some(local) = session.server_addr().and_then(|a| a.as_inet())
        && bound.iter().any(|a| {
            a == local
                || (a.ip().is_unspecified()
                    && a.is_ipv4() == local.is_ipv4()
                    && a.port() == local.port())
        })
        && session.digest().is_some_and(|d| d.ssl_digest.is_some())
    {
        response.insert_header("Alt-Svc", format!("h3=\":{}\"; ma=300", local.port()))?;
    }
    Ok(())
}

#[derive(Default)]
pub struct Server {
    endpoints: HashMap<SocketAddr, Endpoint>,
    tasks: JoinSet<()>,
    flush: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
    timeout: Duration,
}

fn endpoint(server: ServerConfig, addr: SocketAddr) -> std::io::Result<Endpoint> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    Endpoint::new(
        Default::default(),
        Some(server),
        socket.into(),
        Arc::new(quinn::TokioRuntime),
    )
}

impl Server {
    pub fn update(
        &mut self,
        config: &Config,
        listeners: &[(SocketAddr, bool)],
        active: Active,
        stop: Shutdown,
    ) -> Result<(), String> {
        self.timeout = config.shutdown_timeout;
        let crypto = if config.http3 {
            let mut tls = config
                .listeners
                .tls
                .as_deref()
                .ok_or("missing HTTP/3 TLS config")?
                .clone();
            tls.alpn_protocols = vec![b"h3".to_vec()];
            tls.max_early_data_size = 0;
            let mut server = ServerConfig::with_crypto(Arc::new(
                QuicServerConfig::try_from(tls).map_err(|e| format!("HTTP/3 TLS: {e}"))?,
            ));
            // An IP admission decision must hold for the life of the connection.
            server.migration(false);
            Some(server)
        } else {
            None
        };
        while self.tasks.try_join_next().is_some() {}
        self.endpoints.retain(|addr, ep| {
            if crypto.is_some() && listeners.contains(&(*addr, true)) {
                return true;
            }
            ep.close(0u32.into(), b"listener retired");
            false
        });
        if let Some(server) = crypto {
            for &(addr, tls) in listeners {
                if !tls {
                    continue;
                }
                if let Some(ep) = self.endpoints.get_mut(&addr) {
                    ep.set_server_config(Some(server.clone()));
                    continue;
                }
                let endpoint = match endpoint(server.clone(), addr) {
                    Ok(ep) => ep,
                    Err(e) => {
                        eprintln!(
                            "plainroute: HTTP/3 UDP {addr} unavailable ({e}), continuing with HTTPS over TCP"
                        );
                        continue;
                    }
                };
                if self.flush.is_none() {
                    let (tx, rx) = oneshot::channel();
                    self.flush = Some((tx, tokio::spawn(crate::access_log::flush_until(rx))));
                }
                self.tasks
                    .spawn(accept(endpoint.clone(), addr, active.clone(), stop.clone()));
                self.endpoints.insert(addr, endpoint);
            }
            config
                .content
                .h3_bound
                .set(self.endpoints.keys().copied().collect())
                .map_err(|_| "HTTP/3 configured twice")?;
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        if tokio::time::timeout(self.timeout, async {
            while self.tasks.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            self.tasks.shutdown().await;
        }
        for ep in self.endpoints.values() {
            ep.close(0u32.into(), b"shutdown");
        }
        if let Some((tx, handle)) = self.flush.take() {
            let _ = tx.send(());
            let _ = handle.await;
        }
    }
}

async fn accept(ep: Endpoint, addr: SocketAddr, active: Active, mut stop: Shutdown) {
    let proxy = Arc::new(http_proxy(
        &Arc::new(ServerConf {
            upstream_keepalive_pool_size: active.borrow().idle_pool,
            ..Default::default()
        }),
        Plainroute {
            config: active.clone(),
        },
    ));
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _=stop.changed()=>break,
            Some(_)=connections.join_next(),if !connections.is_empty()=>continue,
            incoming=ep.accept()=>{
                let Some(incoming)=incoming else {break};
                let Some(permit)=active.borrow().policy.connection() else {incoming.refuse();continue};
                let proxy=proxy.clone();
                let mut shutdown=stop.clone();
                connections.spawn(async move{
                    let limits = permit.ingress;
                    let _permit=permit;
                    let Ok(conn)=(tokio::select!{_=shutdown.changed()=>return,c=incoming=>c}) else{return};
                    let _=connection(conn,addr,proxy,shutdown,limits).await;
                });
            }
        }
    }
    while connections.join_next().await.is_some() {}
}

fn metadata(remote: SocketAddr, local: SocketAddr) -> Arc<Digest> {
    // Pingora has no per-peer FD for UDP. Populate both lookups eagerly.
    #[cfg(unix)]
    let socket = SocketDigest::from_raw_fd(-1);
    #[cfg(windows)]
    let socket = SocketDigest::from_raw_socket(!0);
    let _ = socket.peer_addr.set(Some(remote.into()));
    let _ = socket.local_addr.set(Some(local.into()));
    let _ = socket.original_dst.set(None);
    Arc::new(Digest {
        socket_digest: Some(Arc::new(socket)),
        ssl_digest: Some(Arc::new(SslDigest::new(
            "QUIC",
            "TLSv1.3",
            None,
            None,
            vec![],
        ))),
        ..Default::default()
    })
}

async fn connection(
    conn: quinn::Connection,
    local: SocketAddr,
    proxy: Proxy,
    mut stop: Shutdown,
    limits: Ingress,
) -> StreamResult {
    let digest = metadata(conn.remote_address(), local);
    let mut h3 = h3::server::builder()
        .max_field_section_size(u64::from(limits.max_fields()))
        .build(h3_quinn::Connection::new(conn))
        .await?;
    let (a, b) = tokio::io::duplex(65536);
    let mut bridge = JoinSet::new();
    let shutdown = stop.clone();
    bridge.spawn(async move {
        let Ok(mut server) = server::handshake(Box::new(a), None).await else {
            return;
        };
        let mut requests = JoinSet::new();
        while let Ok(Some(stream)) = HttpSession::from_h2_conn(&mut server, digest.clone()).await {
            let H2Accept::Session(stream) = stream else {
                continue;
            };
            while requests.try_join_next().is_some() {}
            let proxy = proxy.clone();
            let shutdown = shutdown.clone();
            requests.spawn(async move {
                proxy
                    .process_new_http(ServerSession::new_http2(stream), &shutdown)
                    .await;
            });
        }
    });
    let (client, driver) = h2::client::handshake(b).await?;
    bridge.spawn(async move {
        let _ = driver.await;
    });
    let mut streams = JoinSet::new();
    let mut idle = limits.header.or(limits.keepalive);
    loop {
        tokio::select! {
            _=stop.changed()=>{
                h3.shutdown(0).await?;
                while streams.join_next().await.is_some(){}
                break;
            }
            _=bridge.join_next()=>break,
            _=tokio::time::sleep(idle.unwrap_or_default()), if streams.is_empty() && idle.is_some()=>break,
            Some(_)=streams.join_next(), if !streams.is_empty()=>continue,
            stream=h3.accept()=>{
                let Some(stream)=stream? else{break};
                idle = limits.keepalive;
                streams.spawn(forward(stream,client.clone(),limits.header));
            }
        }
    }
    Ok(())
}

async fn forward(
    resolver: h3::server::RequestResolver<h3_quinn::Connection, Bytes>,
    client: h2::client::SendRequest<Bytes>,
    header_timeout: Option<Duration>,
) -> StreamResult {
    let (mut req, stream) = match header_timeout {
        Some(duration) => tokio::time::timeout(duration, resolver.resolve_request()).await??,
        None => resolver.resolve_request().await?,
    };
    let (mut send, mut recv) = stream.split();
    *req.version_mut() = http::Version::HTTP_2;
    // HEADERS with END_STREAM distinguishes a cacheable request from a
    // streaming upload. Peek only for retrievals without an expected body.
    let retrieval = matches!(req.method().as_str(), "GET" | "HEAD")
        && !req.headers().contains_key("expect")
        && req.headers().get("content-length").is_none_or(|v| v == "0");
    let mut first = None;
    let mut trailers = None;
    let mut ended = false;
    if retrieval {
        match recv.recv_data().await? {
            Some(mut buf) => first = Some(buf.copy_to_bytes(buf.remaining())),
            None => {
                ended = true;
                trailers = recv.recv_trailers().await?;
            }
        }
    }
    let empty = ended && trailers.is_none();
    let (response, mut body) = client.ready().await?.send_request(req, empty)?;
    let upload = async move {
        if empty {
            return StreamResult::Ok(());
        }
        if let Some(chunk) = first {
            v2::write_body(&mut body, chunk, false, None)
                .await
                .map_err(|e| e.to_string())?;
        }
        if !ended {
            while let Some(mut buf) = recv.recv_data().await? {
                let chunk = buf.copy_to_bytes(buf.remaining());
                v2::write_body(&mut body, chunk, false, None)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            trailers = recv.recv_trailers().await?;
        }
        if let Some(headers) = trailers {
            body.send_trailers(headers)?;
        } else {
            body.send_data(Bytes::new(), true)?;
        }
        StreamResult::Ok(())
    };
    let download = async {
        let (mut parts, mut data) = response.await?.into_parts();
        parts.version = http::Version::HTTP_3;
        send.send_response(http::Response::from_parts(parts, ()))
            .await?;
        while let Some(chunk) = data.data().await {
            let chunk = chunk?;
            let n = chunk.len();
            if n > 0 {
                send.send_data(chunk).await?;
                data.flow_control().release_capacity(n)?;
            }
        }
        if let Some(headers) = data.trailers().await? {
            send.send_trailers(headers).await?;
        }
        send.finish().await?;
        StreamResult::Ok(())
    };
    // A server can reject an upload before reading the entire request body.
    tokio::pin!(download);
    tokio::select! {
        result=&mut download=>result,
        result=upload=>{
            // Dropping the upload also drops its H2 send half. Allow a ready
            // early response through, but never wait on an incomplete body.
            if let Err(error)=result {
                return tokio::select!{biased; response=&mut download=>response, _=std::future::ready(())=>Err(error)};
            }
            download.await
        },
    }
}
