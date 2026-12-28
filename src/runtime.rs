use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pingora::listeners::tls::Acceptor;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

mod workers;
use crate::config::Config;
use crate::control::{self, Request};
use crate::pool::HealthChecks;
use workers::Workers;

struct BoundListener {
    socket: TcpListener,
    addr: SocketAddr,
}

async fn bind(addr: SocketAddr) -> Result<BoundListener, String> {
    let tcp = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    // Keep the configured address for reload comparisons, but report the
    // actual port when the OS was asked to choose one.
    let addr = tcp
        .local_addr()
        .map_err(|e| format!("cannot read listener address: {e}"))?;
    Ok(BoundListener { socket: tcp, addr })
}

pub async fn serve(path: PathBuf, input: String, config: Config) -> Result<(), String> {
    let mut changes = Changes {
        server: control::bind(&path)?,
        path,
        observed: input,
        pending: None,
        read_error: None,
    };
    let mut listener = bind(config.listen).await?;
    let mut checks = HealthChecks::new();
    checks.update(&config.pools);
    let count = config.workers.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8)
    });
    let (active, config) = watch::channel(Arc::new(config));
    let mut workers = Workers::start(count, config)?;
    let (shutdown, shutdown_rx) = watch::channel(false);
    let mut clients = JoinSet::new();
    let signal = termination_signal();
    tokio::pin!(signal);
    println!("plainroute listening on {}", listener.addr);

    let stop = loop {
        let current = Arc::clone(&active.borrow());
        let change = tokio::select! {
            result = &mut signal => {
                result.map_err(|e| format!("shutdown signal: {e}"))?;
                break None;
            }
            change = changes.next(&current) => change,
            _ = accept_clients(&listener.socket, &current, &mut workers, &shutdown_rx, &mut clients) => unreachable!(),
        };
        match change {
            Change::Stop(request) => break Some(request),
            Change::Reload {
                config,
                replacement,
                request,
            } => {
                // All fallible work (including binding a new address) is complete.
                // No accepts occur between swapping the listener and publishing.
                if let Some(new) = replacement {
                    listener = new;
                }
                checks.update(&config.pools);
                active.send_replace(config);
                eprintln!("configuration reloaded: listening on {}", listener.addr);
                if let Some(request) = request {
                    tokio::spawn(request.respond(Ok(())));
                }
            }
        }
    };

    drop(listener);
    drop(checks);
    drop(changes);
    shutdown.send_replace(true);
    workers.cleanup().await;
    let limit = active.borrow().shutdown_timeout;
    eprintln!("shutdown started: draining connections for up to {limit:?}");
    let acknowledge = async {
        if let Some(request) = stop {
            request.respond(Ok(())).await;
        }
    };
    tokio::join!(acknowledge, drain(clients, limit));
    Ok(())
}

async fn drain(mut clients: JoinSet<()>, limit: Duration) {
    let finish = async {
        while let Some(result) = clients.join_next().await {
            if let Err(e) = result {
                eprintln!("connection task failed: {e}");
            }
        }
    };
    if timeout(limit, finish).await.is_err() {
        eprintln!(
            "shutdown timeout: closing {} remaining connection(s)",
            clients.len()
        );
        clients.shutdown().await;
    }
}

async fn accept_clients(
    listener: &TcpListener,
    config: &Config,
    workers: &mut Workers,
    shutdown: &watch::Receiver<bool>,
    clients: &mut JoinSet<()>,
) {
    let tls = config
        .tls
        .as_ref()
        .map(|settings| Arc::new(Acceptor::from_server_config(Arc::clone(settings))));
    loop {
        tokio::select! {
            result = clients.join_next(), if !clients.is_empty() => {
                if let Some(Err(e)) = result {
                    eprintln!("connection task failed: {e}");
                }
            }
            result = listener.accept() => match result {
                Ok((socket, peer)) => {
                    if let Err(e) = workers.dispatch(socket, peer, tls.clone(), shutdown.clone(), clients) {
                        eprintln!("cannot dispatch connection: {e}");
                    }
                }
                Err(e) => {
                    eprintln!("accept failed: {e}");
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
}

async fn termination_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut quit = signal(SignalKind::quit())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = term.recv() => Ok(()),
            _ = quit.recv() => Ok(()),
        }
    }
    #[cfg(windows)]
    tokio::signal::ctrl_c().await
}

enum Change {
    Stop(Request),
    Reload {
        config: Arc<Config>,
        replacement: Option<BoundListener>,
        request: Option<Request>,
    },
}

struct Changes {
    server: control::Server,
    path: PathBuf,
    observed: String,
    pending: Option<String>,
    read_error: Option<std::io::ErrorKind>,
}

impl Changes {
    async fn next(&mut self, current: &Arc<Config>) -> Change {
        loop {
            let request = tokio::select! {
                // Only race the cancel-safe accept against the timer. Once
                // connected, finish reading the command even if the timer fires.
                connection = self.server.accept() => {
                    let connection = match connection {
                        Ok(stream) => stream,
                        Err(e) => {
                            eprintln!("control channel error: {e}");
                            sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    let Some(req) = Request::read(connection).await else { continue };
                    if req.stop {
                        return Change::Stop(req);
                    }
                    Some(req)
                }
                _ = sleep(Duration::from_millis(250)), if current.auto_reload => None,
            };
            let input = match tokio::fs::read_to_string(&self.path).await {
                Ok(input) => input,
                Err(e) => {
                    self.pending = None;
                    let message = format!("cannot read {}: {e}", self.path.display());
                    if self.read_error != Some(e.kind()) || request.is_some() {
                        eprintln!("reload failed: {message}");
                    }
                    self.read_error = Some(e.kind());
                    if let Some(req) = request {
                        req.respond(Err(message)).await;
                    }
                    continue;
                }
            };
            self.read_error = None;
            // Require two identical reads for automatic changes. Manual reload
            // bypasses the debounce and re-resolves names even for identical text.
            if request.is_none() {
                if self.observed == input {
                    self.pending = None;
                    continue;
                }
                if self.pending.as_ref() != Some(&input) {
                    self.pending = Some(input);
                    continue;
                }
            }
            self.pending = None;
            self.observed = input;
            match prepare(
                self.observed.clone(),
                self.path.clone(),
                Arc::clone(current),
            )
            .await
            {
                Ok((config, replacement)) => {
                    return Change::Reload {
                        config,
                        replacement,
                        request,
                    };
                }
                Err(error) => {
                    eprintln!("reload failed: {error}");
                    if let Some(req) = request {
                        req.respond(Err(error)).await;
                    }
                }
            }
        }
    }
}

async fn prepare(
    input: String,
    path: PathBuf,
    current: Arc<Config>,
) -> Result<(Arc<Config>, Option<BoundListener>), String> {
    let listen = current.listen;
    // DNS and certificate file reads can block. Keep serving the old snapshot.
    let parse = tokio::task::spawn_blocking(move || Config::load(&input, &path, Some(&current)));
    let config = timeout(Duration::from_secs(15), parse)
        .await
        .map_err(|_| "configuration validation timed out")?
        .map_err(|e| format!("validation failed: {e}"))??;
    let replacement = if config.listen != listen {
        Some(bind(config.listen).await?)
    } else {
        None
    };
    Ok((Arc::new(config), replacement))
}
