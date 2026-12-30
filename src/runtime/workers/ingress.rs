//! Optional transport limits. Plainroute delegates parsing, body streaming,
//! upgrades and graceful HTTP/2 shutdown to Pingora.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::BytesMut;
use pingora::apps::{HttpServerApp, HttpServerOptions, ReusedHttpStream, ServerApp};
use pingora::protocols::{
    Stream,
    http::{ServerSession, v2::server},
};
use pingora::proxy::HttpProxy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, timeout, timeout_at};

use crate::{Plainroute, admission::Ingress};

type Proxy = Arc<HttpProxy<Plainroute>>;
type Shutdown = watch::Receiver<bool>;
pub(super) const DEFAULT_READ: Duration = Duration::from_secs(60);

// This matches Pingora's HTTP/1 parser ceiling. Never pre-buffer more than
// the parser will accept, even when only the timeout was configured.
const MAX_HEADER: usize = 1_048_575;

pub(super) async fn http1(
    mut stream: Stream,
    proxy: Proxy,
    mut shutdown: Shutdown,
    limits: Ingress,
    started: Instant,
) {
    let mut previous: Option<pingora::apps::HttpPersistentSettings> = None;
    loop {
        if *shutdown.borrow() {
            return;
        }
        let first = previous.is_none();
        let prefix = tokio::select! {
            _ = shutdown.changed() => return,
            result = header(&mut stream, limits, first.then_some(started)) => result,
        };
        let Some(prefix) = prefix else { return };
        let mut session = ServerSession::new_http1(stream);
        if let Some(settings) = previous.take() {
            settings.apply_to_session(&mut session);
        } else {
            session.set_keepalive(Some(DEFAULT_READ.as_secs()));
        }
        // Feed every byte back to the normal parser, including any body
        // bytes coalesced with the header in the same socket read. Keep
        // pipelining disabled so Pingora closes on overread and never
        // replays a queued request past these checks on a later iteration.
        session.set_pipelined_prefix(prefix);
        let reused = proxy.process_new_http(session, &shutdown).await;
        let Some(reused) = reused else { return };
        (stream, previous) = reused.consume();
    }
}

async fn header(stream: &mut Stream, limits: Ingress, first: Option<Instant>) -> Option<BytesMut> {
    let max = limits.max_header.unwrap_or(MAX_HEADER).min(MAX_HEADER);
    let mut start = first;
    let mut buf = BytesMut::with_capacity(4096);
    let mut line_empty = true;
    let mut seen_request = false;
    loop {
        let old_len = buf.len();
        let deadline = match start {
            Some(start) => start + limits.header.unwrap_or(DEFAULT_READ),
            None => Instant::now() + limits.keepalive.unwrap_or(DEFAULT_READ),
        };
        let mut chunk = (&mut *stream).take((MAX_HEADER - old_len).min(8192) as u64);
        let n = timeout_at(deadline, chunk.read_buf(&mut buf))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        start.get_or_insert_with(Instant::now);

        // Only look for an empty line after the request begins. Ignore leading
        // blank lines, scan each byte once, and leave all syntax checks to Pingora.
        for &byte in buf[old_len..].iter().take(max - old_len) {
            match byte {
                b'\n' if line_empty && seen_request => return Some(buf),
                b'\n' => line_empty = true,
                b'\r' => (),
                _ => {
                    line_empty = false;
                    seen_request = true;
                }
            }
        }
        if buf.len() >= max {
            const TOO_LARGE: &[u8] = b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = timeout(Duration::from_secs(1), async {
                stream.write_all(TOO_LARGE).await?;
                stream.flush().await
            })
            .await;
            return None;
        }
    }
}

// Use Pingora's HTTP/2 accept loop so per-connection malformed-stream
// budgets, active stream tracking and GOAWAY behavior remain intact.
struct H2 {
    proxy: Proxy,
    options: HttpServerOptions,
    max_fields: u32,
    accepted: Notify,
}

#[async_trait]
impl HttpServerApp for H2 {
    async fn process_new_http(
        self: &Arc<Self>,
        session: ServerSession,
        shutdown: &Shutdown,
    ) -> Option<ReusedHttpStream> {
        self.accepted.notify_one();
        self.proxy.process_new_http(session, shutdown).await
    }

    fn server_options(&self) -> Option<&HttpServerOptions> {
        Some(&self.options)
    }

    fn h2_options(&self) -> Option<server::H2Options> {
        let mut opts = server::default_h2_options();
        opts.max_header_list_size(self.max_fields);
        Some(opts)
    }
}

pub(super) async fn http2(
    stream: Stream,
    proxy: Proxy,
    shutdown: Shutdown,
    limits: Ingress,
    started: Instant,
) {
    let mut options = proxy.server_options.clone().unwrap_or_default();
    options.h2_idle_timeout = limits.keepalive;
    let app = Arc::new(H2 {
        proxy,
        options,
        max_fields: limits.max_fields(),
        accepted: Notify::new(),
    });
    let mut connection = app.process_new(stream, &shutdown);
    if let Some(duration) = limits.header {
        tokio::select! {
            _ = tokio::time::sleep_until(started + duration) => return,
            _ = &mut connection => return,
            _ = app.accepted.notified() => {}
        }
    }
    connection.await;
}
