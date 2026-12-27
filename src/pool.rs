use std::net::SocketAddr;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use pingora::connectors::http::v1::Connector;
use pingora::prelude::{HttpPeer, RequestHeader, Result};
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

#[derive(Debug, PartialEq, Eq)]
pub struct Upstream {
    pub addr: SocketAddr,
    pub host: String,
}

#[derive(Debug)]
pub struct HealthCheck {
    pub path: String,
    pub every: Duration,
    pub timeout: Duration,
}

#[derive(Debug)]
pub struct Pool {
    servers: Vec<Arc<Upstream>>,
    health: Option<HealthCheck>,
    ready: RwLock<Vec<usize>>,
    next: AtomicUsize,
}

impl Pool {
    pub fn new(servers: Vec<Upstream>, health: Option<HealthCheck>) -> Self {
        let ready = if health.is_some() {
            Vec::new()
        } else {
            (0..servers.len()).collect()
        };
        Self {
            servers: servers.into_iter().map(Arc::new).collect(),
            health,
            ready: RwLock::new(ready),
            next: AtomicUsize::new(0),
        }
    }

    pub fn select(&self) -> Option<Arc<Upstream>> {
        let ready = self.ready.read().unwrap_or_else(|err| err.into_inner());
        if ready.is_empty() {
            return None;
        }
        let index = self.next.fetch_add(1, Ordering::Relaxed) % ready.len();
        Some(Arc::clone(&self.servers[ready[index]]))
    }

    // Keep the configured order even when probes complete out of order.
    fn set_ready(&self, index: usize, healthy: bool) {
        let mut ready = self.ready.write().unwrap_or_else(|err| err.into_inner());
        match (ready.binary_search(&index), healthy) {
            (Err(pos), true) => ready.insert(pos, index),
            (Ok(pos), false) => {
                ready.remove(pos);
            }
            _ => {}
        }
    }
}

impl HealthCheck {
    async fn probe(&self, connector: &Connector, server: &Upstream) -> Result<bool> {
        let peer = HttpPeer::new(server.addr, false, String::new());
        let (mut session, _) = connector.get_http_session(&peer).await?;
        let mut request = RequestHeader::build("GET", self.path.as_bytes(), Some(2))?;
        request.insert_header("Host", server.host.as_str())?;
        request.insert_header("Connection", "close")?;
        session.write_request_header(Box::new(request)).await?;
        loop {
            session.read_response().await?;
            let Some(status) = session.get_status() else {
                return Ok(false);
            };
            if !status.is_informational() || status == 101 {
                return Ok(status.is_success());
            }
        }
    }
}

pub struct HealthChecks(Vec<(String, Arc<Pool>)>);

impl HealthChecks {
    pub fn new<'a>(pools: impl Iterator<Item = (&'a String, &'a Arc<Pool>)>) -> Option<Self> {
        let checked: Vec<_> = pools
            .filter(|(_, pool)| pool.health.is_some())
            .map(|(name, pool)| (name.clone(), Arc::clone(pool)))
            .collect();
        (!checked.is_empty()).then_some(Self(checked))
    }
}

#[async_trait]
impl BackgroundService for HealthChecks {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let connector = Arc::new(Connector::new(None));
        let mut checks = JoinSet::new();
        for (name, pool) in &self.0 {
            for index in 0..pool.servers.len() {
                let pool = Arc::clone(pool);
                let name = name.clone();
                let connector = Arc::clone(&connector);
                checks.spawn(async move {
                    let Some(check) = &pool.health else { return };
                    let server = &pool.servers[index];
                    let mut previous = None;
                    loop {
                        let healthy = matches!(
                            timeout(check.timeout, check.probe(&connector, server)).await,
                            Ok(Ok(true))
                        );
                        if previous != Some(healthy) {
                            pool.set_ready(index, healthy);
                            let state = if healthy { "healthy" } else { "unhealthy" };
                            eprintln!("health pool={name} server={} state={state}", server.host);
                            previous = Some(healthy);
                        }
                        sleep(check.every).await;
                    }
                });
            }
        }
        // Dropping the set cancels pending probes and timers together.
        let _ = shutdown.changed().await;
    }
}
