use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;
mod ingress;

use pingora::apps::ServerApp;
use pingora::listeners::tls::Acceptor;
use pingora::protocols::l4::stream::Stream;
use pingora::protocols::{GetSocketDigest, SocketDigest};
use pingora::proxy::{HttpProxy, http_proxy};
use pingora::server::configuration::ServerConf;
use pingora::services::listening::Service;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::runtime::{Builder, Handle};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;

use crate::{Plainroute, config::Config};

// Keep a connection and its upstream pool on one reactor for their lifetime.
// The control runtime still owns the listener, reloads and the shutdown deadline.
struct Worker {
    handle: Handle,
    proxy: Arc<HttpProxy<Plainroute>>,
    h2c: Arc<HttpProxy<Plainroute>>,
    stop: oneshot::Sender<()>,
    thread: thread::JoinHandle<()>,
}

pub(super) struct Workers {
    workers: Vec<Worker>,
    next: usize,
}

impl Workers {
    pub fn start(count: usize, config: watch::Receiver<Arc<Config>>) -> Result<Self, String> {
        let mut pool = Self {
            workers: Vec::with_capacity(count),
            next: 0,
        };
        let conf = Arc::new(ServerConf {
            upstream_keepalive_pool_size: config.borrow().idle_pool,
            ..Default::default()
        });
        for i in 0..count {
            // Check for new socket events regularly even with a busy task queue.
            let rt = Builder::new_current_thread()
                .event_interval(8)
                .enable_all()
                .build()
                .map_err(|e| format!("cannot build worker runtime: {e}"))?;
            let handle = rt.handle().clone();
            let proxy = Arc::new(http_proxy(
                &conf,
                Plainroute {
                    config: config.clone(),
                },
            ));
            let mut h2c = http_proxy(
                &conf,
                Plainroute {
                    config: config.clone(),
                },
            );
            h2c.server_options.get_or_insert_default().h2c = true;
            let (stop, closed) = oneshot::channel();
            let thread = thread::Builder::new()
                .name(format!("plainroute-{i}"))
                .spawn(move || {
                    rt.block_on(crate::access_log::flush_until(closed));
                    rt.shutdown_background();
                })
                .map_err(|e| format!("cannot start worker: {e}"))?;
            pool.workers.push(Worker {
                handle,
                proxy,
                h2c: Arc::new(h2c),
                stop,
                thread,
            });
        }
        Ok(pool)
    }

    pub fn dispatch(
        &mut self,
        socket: TcpStream,
        peer: SocketAddr,
        tls: Option<Arc<Acceptor>>,
        mut shutdown: watch::Receiver<bool>,
        clients: &mut JoinSet<()>,
        permit: crate::policy::Permit,
    ) -> io::Result<()> {
        let worker = &self.workers[self.next];
        self.next = (self.next + 1) % self.workers.len();
        let proxy = Arc::clone(&worker.proxy);
        let h2c = Arc::clone(&worker.h2c);
        let socket = socket.into_std()?;
        clients.spawn_on(
            async move {
                let limits = permit.ingress;
                let _permit = permit;
                let mut stream = match register(socket, peer) {
                    Ok(stream) => stream,
                    Err(e) => {
                        eprintln!("cannot register client socket: {e}");
                        return;
                    }
                };
                let started;
                let stream: pingora::protocols::Stream = match tls {
                    Some(acceptor) => {
                        let Some(tls) = crate::tls::accept(&acceptor, stream, &mut shutdown).await
                        else {
                            return;
                        };
                        started = tokio::time::Instant::now();
                        tls
                    }
                    None => {
                        started = tokio::time::Instant::now();
                        let protocol = tokio::select! {
                            _ = shutdown.changed() => return,
                            result = tokio::time::timeout(limits.header.unwrap_or(ingress::DEFAULT_READ), http2_preface(&mut stream)) => result,
                        };
                        match protocol {
                            Ok(Ok(true)) => {
                                if limits.enabled() {
                                    ingress::http2(Box::new(stream),h2c,shutdown,limits,started).await;
                                } else {
                                    Service::handle_event(Box::new(stream), h2c, shutdown).await;
                                }
                                return;
                            }
                            Ok(Ok(false)) => Box::new(stream),
                            _ => return,
                        }
                    }
                };
                if !limits.enabled() {
                    Service::handle_event(stream, proxy, shutdown).await;
                } else if matches!(stream.selected_alpn_proto(), Some(pingora::protocols::ALPN::H2)) {
                    ingress::http2(stream,proxy,shutdown,limits,started).await;
                } else {
                    ingress::http1(stream,proxy,shutdown,limits,started).await;
                }
            },
            &worker.handle,
        );
        Ok(())
    }

    pub async fn cleanup(&self) {
        for worker in &self.workers {
            worker.proxy.cleanup().await;
            worker.h2c.cleanup().await;
        }
    }
}

// Pingora's h2c peek waits for 24 bytes even for short HTTP/1 requests.
// Match progressively before handing a complete preface to the h2c service.
// This also keeps stalled first reads cancellable on graceful shutdown.
async fn http2_preface(stream: &mut Stream) -> io::Result<bool> {
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let mut buf = [0; PREFACE.len()];
    let mut filled = 0;
    while filled < buf.len() && PREFACE.starts_with(&buf[..filled]) {
        let n = stream.read(&mut buf[filled..]).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        filled += n;
    }
    stream.rewind(&buf[..filled]);
    Ok(buf == PREFACE)
}

impl Drop for Workers {
    fn drop(&mut self) {
        for worker in self.workers.drain(..) {
            let _ = worker.stop.send(());
            if worker.thread.join().is_err() {
                eprintln!("worker thread failed");
            }
        }
    }
}

fn register(socket: std::net::TcpStream, peer: SocketAddr) -> io::Result<Stream> {
    #[cfg(unix)]
    use std::os::fd::AsRawFd;
    #[cfg(windows)]
    use std::os::windows::io::AsRawSocket;

    if let Err(e) = socket.set_nodelay(true) {
        eprintln!("TCP_NODELAY failed: {e}");
    }
    let socket = TcpStream::from_std(socket)?;
    #[cfg(unix)]
    let digest = SocketDigest::from_raw_fd(socket.as_raw_fd());
    #[cfg(windows)]
    let digest = SocketDigest::from_raw_socket(socket.as_raw_socket());
    let _ = digest.peer_addr.set(Some(peer.into()));
    let mut stream = Stream::from(socket);
    stream.set_socket_digest(digest);
    Ok(stream)
}
