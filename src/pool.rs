use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use pingora::connectors::http::v1::Connector;
use pingora::prelude::{HttpPeer, RequestHeader, Result};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

#[derive(Debug, PartialEq, Eq)]
pub struct Upstream {
    pub addr: SocketAddr,
    pub host: String,
}

#[derive(Debug, PartialEq, Eq)]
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
        Self {
            servers: servers.into_iter().map(Arc::new).collect(),
            health,
            // Only pools with active probes need a mutable set of ready servers.
            ready: RwLock::new(Vec::new()),
            next: AtomicUsize::new(0),
        }
    }

    // Called while constructing a candidate, before routes refer to it.
    pub fn reuse(mut self, previous: Option<&Arc<Self>>) -> Arc<Self> {
        if let Some(old) = previous
            && self.health == old.health
        {
            if self.servers == old.servers {
                return Arc::clone(old);
            }
            if self.health.is_some() {
                let ready = old.ready.read().unwrap_or_else(|e| e.into_inner());
                let retained = self
                    .servers
                    .iter()
                    .enumerate()
                    .filter_map(|(i, server)| {
                        ready
                            .iter()
                            .any(|&j| old.servers[j] == *server)
                            .then_some(i)
                    })
                    .collect();
                self.ready = RwLock::new(retained);
            }
        }
        Arc::new(self)
    }

    pub fn select(&self) -> Option<Arc<Upstream>> {
        // The membership of an unchecked pool is immutable until reload.
        if self.health.is_none() {
            return match self.servers.as_slice() {
                [] => None,
                [only] => Some(Arc::clone(only)),
                servers => {
                    let index = self.next.fetch_add(1, Ordering::Relaxed) % servers.len();
                    Some(Arc::clone(&servers[index]))
                }
            };
        }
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

// Keep the tasks of unchanged pools alive, including sleeping or pending checks.
// Dropping a JoinSet cancels every probe belonging to a replaced or removed pool.
pub struct HealthChecks {
    connector: Arc<Connector>,
    tasks: HashMap<String, (Arc<Pool>, JoinSet<()>)>,
}

impl HealthChecks {
    pub fn new() -> Self {
        Self {
            connector: Arc::new(Connector::new(None)),
            tasks: HashMap::new(),
        }
    }

    pub fn update(&mut self, pools: &HashMap<String, Arc<Pool>>) {
        self.tasks
            .retain(|name, (pool, _)| pools.get(name).is_some_and(|new| Arc::ptr_eq(pool, new)));
        for (name, pool) in pools {
            if pool.health.is_none() || self.tasks.contains_key(name) {
                continue;
            }
            let mut checks = JoinSet::new();
            for index in 0..pool.servers.len() {
                let pool = Arc::clone(pool);
                let name = name.clone();
                let connector = Arc::clone(&self.connector);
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
            self.tasks.insert(name.clone(), (Arc::clone(pool), checks));
        }
    }
}
