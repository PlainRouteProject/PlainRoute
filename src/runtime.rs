use std::future::poll_fn;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use pingora::listeners::tls::Acceptor;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

#[cfg(target_os = "linux")]
mod upgrade;
mod workers;
use crate::config::Config;
use crate::control::{self, Request};
use crate::pool::HealthChecks;
use workers::Workers;

struct BoundListener {
    socket: Arc<TcpListener>,
    configured: SocketAddr,
    addr: SocketAddr,
    tls: Option<Arc<Acceptor>>,
}

fn bind_tcp(addr: SocketAddr) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

async fn bind_all(
    config: &Config,
    current: &[BoundListener],
    inherited: Option<Vec<TcpListener>>,
) -> Result<Vec<BoundListener>, String> {
    let mut inherited = inherited.map(Vec::into_iter);
    let settings = &config.listeners;
    let tls = settings
        .tls
        .as_ref()
        .map(|settings| Arc::new(Acceptor::from_server_config(Arc::clone(settings))));
    let mut listeners = Vec::with_capacity(settings.addresses.len());
    let mut bound = Vec::with_capacity(settings.addresses.len());
    // Reserve all exact matches before reusing a socket for a protocol
    // change. This keeps both ephemeral ports stable across reordering.
    for &(configured, secure) in &settings.addresses {
        let unchanged = current
            .iter()
            .find(|old| old.configured == configured && old.tls.is_some() == secure);
        let existing = unchanged.or_else(|| {
            current.iter().find(|old| {
                old.configured == configured
                    && !settings
                        .addresses
                        .contains(&(configured, old.tls.is_some()))
            })
        });
        let socket = match existing {
            Some(old) => Arc::clone(&old.socket),
            None if inherited.is_some() => Arc::new(
                inherited
                    .as_mut()
                    .and_then(Iterator::next)
                    .ok_or("missing inherited listener")?,
            ),
            None => Arc::new(
                bind_tcp(configured).map_err(|e| format!("cannot listen on {configured}: {e}"))?,
            ),
        };
        let addr = socket
            .local_addr()
            .map_err(|e| format!("cannot read listener address: {e}"))?;
        bound.push((addr, secure));
        listeners.push(BoundListener {
            socket,
            configured,
            addr,
            tls: if secure { tls.clone() } else { None },
        });
    }
    settings.set_bound(bound);
    Ok(listeners)
}

fn bind_admin(config: &Config) -> Result<Option<Arc<TcpListener>>, String> {
    config
        .admin
        .as_ref()
        .map(|s| {
            bind_tcp(s.addr)
                .map(Arc::new)
                .map_err(|e| format!("cannot bind admin {}: {e}", s.addr))
        })
        .transpose()
}

pub async fn serve(
    path: PathBuf,
    input: crate::expand::Expanded,
    config: Config,
    upgrading: bool,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let mut fingerprint = input.fingerprint();
    #[cfg(target_os = "linux")]
    let (server, admin_listener, inherited, handoff) = if upgrading {
        if config.http3 || !config.streams.is_empty() {
            return Err("upgrade supports HTTP and HTTPS listeners only".into());
        }
        if config.listeners.automatic.values().any(|a| !a.ready()) {
            return Err(
                "upgrade needs a valid cached certificate for every automatic domain".into(),
            );
        }
        let stream = control::connect_upgrade(&path).await?;
        let (control, admin, sockets, channel) =
            upgrade::receive(stream, fingerprint, &config).await?;
        (
            control::Server::inherited(control),
            admin.map(Arc::new),
            Some(sockets),
            Some(channel),
        )
    } else {
        (control::bind(&path)?, bind_admin(&config)?, None, None)
    };
    #[cfg(not(target_os = "linux"))]
    let (server, admin_listener, inherited) = {
        if upgrading {
            return Err("binary upgrade requires Linux".into());
        }
        (control::bind(&path)?, bind_admin(&config)?, None)
    };
    let admin_addr = admin_listener
        .as_ref()
        .map(|l| l.local_addr())
        .transpose()
        .map_err(|e| e.to_string())?;
    let mut changes = Changes {
        server,
        path,
        observed: input,
        pending: None,
        read_error: None,
    };
    let mut listeners = bind_all(&config, &[], inherited).await?;
    let mut streams = crate::stream::Server::default();
    let prepared = streams.prepare(&config.streams)?;
    config.open_logs()?;
    let mut checks = HealthChecks::new();
    checks.update(&config.pools);
    let count = config.workers.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8)
    });
    let active = Arc::new(arc_swap::ArcSwap::from_pointee(config));
    let mut workers = Workers::start(count, Arc::clone(&active))?;
    let (shutdown, shutdown_rx) = watch::channel(false);
    let mut quic = crate::http3::Server::default();
    let mut renewals = crate::acme::Renewals::default();
    {
        let config = active.load();
        quic.update(
            &config,
            config.listeners.bound(),
            Arc::clone(&active),
            shutdown_rx.clone(),
        )?;
    }
    streams.apply(prepared);
    let mut clients = JoinSet::new();
    let signal = termination_signal();
    tokio::pin!(signal);
    // Write all addresses together so a supervisor observing the first line
    // can immediately discover every OS-assigned port.
    let startup = listeners
        .iter()
        .map(|l| format!("plainroute listening on {}\n", l.addr))
        .collect::<String>();
    #[cfg(target_os = "linux")]
    if let Some(channel) = handoff {
        timeout(Duration::from_secs(8), async {
            while active
                .load()
                .pools
                .values()
                .any(|p| p.healthy_servers() == 0)
            {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| "replacement upstream readiness timed out")?;
        upgrade::ready(channel).await?;
    }
    renewals.update(&active.load().listeners.automatic);
    let admin_task = admin_listener
        .as_ref()
        .zip(admin_addr)
        .map(|(listener, addr)| {
            crate::admin::start(
                Arc::clone(listener),
                addr,
                changes.path.clone(),
                Arc::clone(&active),
            )
        });
    let admin_startup = admin_addr
        .map(|addr| format!("plainroute admin listening on {addr}\n"))
        .unwrap_or_default();
    // A disconnected log reader cannot undo a successful socket handoff.
    let _ = std::io::Write::write_all(
        &mut std::io::stdout().lock(),
        format!("{startup}{}{admin_startup}", streams.startup()).as_bytes(),
    );

    let stop = loop {
        let current = active.load_full();
        let change = tokio::select! {
            result = &mut signal => {
                result.map_err(|e| format!("shutdown signal: {e}"))?;
                break None;
            }
            change = changes.next(&current, &listeners) => change,
            _ = accept_clients(&listeners, &current, &mut workers, &shutdown_rx, &mut clients) => unreachable!(),
        };
        match change {
            Change::Stop(request) => break Some(request),
            #[cfg(target_os = "linux")]
            Change::Upgrade(request) => {
                if current.http3 || !current.streams.is_empty() {
                    continue;
                }
                let result = tokio::select! {
                    result=upgrade::offer(request.stream,fingerprint,changes.server.listener(),admin_listener.as_deref(),&listeners)=>result,
                    result=&mut signal=>{result.map_err(|e|format!("shutdown signal: {e}"))?;break None;},
                    _=accept_clients(&listeners,&current,&mut workers,&shutdown_rx,&mut clients)=>unreachable!(),
                };
                match result {
                    Ok(()) => break None,
                    Err(e) => eprintln!("upgrade failed, continuing to serve: {e}"),
                }
            }
            Change::Reload {
                config,
                replacement,
                request,
            } => {
                let prepared = match streams.prepare(&config.streams) {
                    Ok(p) => p,
                    Err(error) => {
                        eprintln!("reload failed: {error}");
                        if let Some(req) = request {
                            tokio::spawn(req.respond(Err(error)));
                        }
                        continue;
                    }
                };
                if let Err(error) = quic.update(
                    &config,
                    config.listeners.bound(),
                    Arc::clone(&active),
                    shutdown_rx.clone(),
                ) {
                    eprintln!("reload failed: {error}");
                    if let Some(request) = request {
                        tokio::spawn(request.respond(Err(error)));
                    }
                    continue;
                }
                // Every bind and certificate check succeeded. No TCP accepts
                // occur between swapping sockets and publishing the routes.
                streams.apply(prepared);
                listeners = replacement;
                renewals.update(&config.listeners.automatic);
                checks.update(&config.pools);
                #[cfg(target_os = "linux")]
                {
                    fingerprint = changes.observed.fingerprint();
                }
                active.store(config);
                for listener in &listeners {
                    eprintln!("configuration reloaded: listening on {}", listener.addr);
                }
                if let Some(request) = request {
                    tokio::spawn(request.respond(Ok(())));
                }
            }
        }
    };

    if let Some(task) = admin_task {
        task.abort();
        let _ = task.await;
    }
    drop(admin_listener);
    drop(listeners);
    drop(checks);
    drop(changes);
    shutdown.send_replace(true);
    drop(renewals);
    workers.cleanup().await;
    let limit = active.load().shutdown_timeout;
    eprintln!("shutdown started: draining connections for up to {limit:?}");
    let acknowledge = async {
        if let Some(request) = stop {
            request.respond(Ok(())).await;
        }
    };
    tokio::join!(
        acknowledge,
        drain(clients, limit),
        quic.shutdown(),
        streams.shutdown(limit)
    );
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
    listeners: &[BoundListener],
    config: &Config,
    workers: &mut Workers,
    shutdown: &watch::Receiver<bool>,
    clients: &mut JoinSet<()>,
) {
    let mut next = 0;
    loop {
        tokio::select! {
            result = clients.join_next(), if !clients.is_empty() => {
                if let Some(Err(e)) = result {
                    eprintln!("connection task failed: {e}");
                }
            }
            // Rotate the starting point to serve busy ports fairly. Each
            // pending socket registers this task as its only accept waiter.
            result = poll_fn(|cx| {
                for _ in 0..listeners.len() {
                    let listener = &listeners[next];
                    next = (next + 1) % listeners.len();
                    if let Poll::Ready(result) = listener.socket.poll_accept(cx) {
                        return Poll::Ready(result.map(|(socket, peer)| (socket, peer, listener.tls.clone())));
                    }
                }
                Poll::Pending
            }) => match result {
                Ok((socket, peer, tls)) => {
                    let Some(permit) = config.policy.connection() else { continue };
                    if let Err(e) = workers.dispatch(socket, peer, tls, shutdown.clone(), clients, permit) {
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
    #[cfg(target_os = "linux")]
    Upgrade(Request),
    Stop(Request),
    Reload {
        config: Arc<Config>,
        replacement: Vec<BoundListener>,
        request: Option<Request>,
    },
}

struct Changes {
    server: control::Server,
    path: PathBuf,
    observed: crate::expand::Expanded,
    pending: Option<crate::expand::Expanded>,
    read_error: Option<String>,
}

impl Changes {
    async fn next(&mut self, current: &Arc<Config>, listeners: &[BoundListener]) -> Change {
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
                    #[cfg(target_os="linux")]
                    if req.upgrade {return Change::Upgrade(req)}
                    if req.stop {
                        return Change::Stop(req);
                    }
                    Some(req)
                }
                _ = sleep(Duration::from_millis(250)), if current.auto_reload => None,
            };
            let input = match crate::expand::read_async(self.path.clone()).await {
                Ok(input) => input,
                Err(e) => {
                    self.pending = None;
                    let message = e.to_string();
                    if self.read_error.as_ref() != Some(&message) || request.is_some() {
                        eprintln!("reload failed: {message}");
                    }
                    self.read_error = Some(message.clone());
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
                listeners,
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
    input: crate::expand::Expanded,
    path: PathBuf,
    current: Arc<Config>,
    listeners: &[BoundListener],
) -> Result<(Arc<Config>, Vec<BoundListener>), String> {
    // DNS and certificate file reads can block. Keep serving the old snapshot.
    let parse = tokio::task::spawn_blocking(move || {
        let config = input.load(&path, Some(&current))?;
        config.open_logs()?;
        Ok::<_, String>(config)
    });
    let config = timeout(Duration::from_secs(15), parse)
        .await
        .map_err(|_| "configuration validation timed out")?
        .map_err(|e| format!("validation failed: {e}"))??;
    let replacement = bind_all(&config, listeners, None).await?;
    Ok((Arc::new(config), replacement))
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn wildcards_can_share_a_port_across_families() {
    let v6 = match bind_tcp("[::]:0".parse().unwrap()) {
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(nix::libc::EAFNOSUPPORT | nix::libc::EADDRNOTAVAIL)
            ) =>
        {
            return;
        }
        result => result.unwrap(),
    };
    let port = v6.local_addr().unwrap().port();
    let v4 = bind_tcp(([0, 0, 0, 0], port).into()).unwrap();
    assert_eq!(v4.local_addr().unwrap().port(), port);
}
