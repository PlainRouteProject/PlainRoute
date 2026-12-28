use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::SocketAddr;
use std::ops::Deref;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use pingora::connectors::http::Connector;
use pingora::prelude::{HttpPeer, RequestHeader, Result};
use pingora::utils::tls::WrappedX509;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

#[derive(Debug)]
pub struct Upstream {
    pub addr: SocketAddr,
    pub host: String,
    server_name: Option<String>,
    ca: Option<Arc<[WrappedX509]>>,
    h2: bool,
    weight: u16,
    group_key: u64,
    active: Arc<AtomicUsize>,
}

impl Upstream {
    pub fn new(
        addr: SocketAddr,
        host: String,
        server_name: Option<String>,
        ca: Option<Arc<[WrappedX509]>>,
        h2: bool,
        weight: u16,
    ) -> Self {
        // Pingora's connection pool key does not include per-peer roots or ALPN.
        // Never reuse a connection authenticated with a different trust policy.
        let mut group = DefaultHasher::new();
        host.hash(&mut group);
        h2.hash(&mut group);
        for cert in ca.iter().flat_map(|certs| certs.iter()) {
            cert.borrow_raw_cert().hash(&mut group);
        }
        Self {
            addr,
            host,
            server_name,
            ca,
            h2,
            weight,
            group_key: group.finish(),
            active: Arc::default(),
        }
    }

    pub fn peer(&self) -> HttpPeer {
        let mut peer = HttpPeer::new(
            self.addr,
            self.server_name.is_some(),
            self.server_name.clone().unwrap_or_default(),
        );
        peer.options.ca = self.ca.clone();
        peer.group_key = self.group_key;
        if self.h2 {
            peer.options.set_http_version(2, 2);
            peer.options.max_h2_streams = 100;
        }
        peer
    }

    pub fn same_endpoint(&self, other: &Self) -> bool {
        self.addr == other.addr && self.host == other.host && self.server_name == other.server_name
    }

    fn same_transport(&self, other: &Self) -> bool {
        self.same_endpoint(other) && self.h2 == other.h2 && self.group_key == other.group_key
    }
}

impl PartialEq for Upstream {
    fn eq(&self, other: &Self) -> bool {
        self.same_transport(other) && self.weight == other.weight
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct HealthCheck {
    pub path: String,
    pub every: Duration,
    pub timeout: Duration,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Balance {
    RoundRobin,
    Least,
}

// A lease lives in the request context, including upgraded connections and
// individual HTTP/2 streams. Dropping it also handles errors and cancellation.
pub struct Selection {
    server: Arc<Upstream>,
    tracked: bool,
}

impl Deref for Selection {
    type Target = Upstream;
    fn deref(&self) -> &Self::Target {
        &self.server
    }
}

impl Drop for Selection {
    fn drop(&mut self) {
        if self.tracked {
            self.server.active.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[derive(Debug)]
pub struct Pool {
    servers: Vec<Arc<Upstream>>,
    health: Option<HealthCheck>,
    ready: RwLock<Vec<usize>>,
    next: AtomicUsize,
    balance: Balance,
    scheduler: Option<Mutex<Scheduler>>,
}

#[derive(Debug)]
struct Scheduler {
    scores: Vec<i64>,
    // Reuse storage while selecting the least loaded group on each request.
    candidates: Vec<usize>,
}

impl Pool {
    pub fn new(servers: Vec<Upstream>, health: Option<HealthCheck>) -> Self {
        Self::with_balance(servers, health, Balance::RoundRobin)
    }

    pub fn with_balance(
        servers: Vec<Upstream>,
        health: Option<HealthCheck>,
        balance: Balance,
    ) -> Self {
        let scheduler = (balance == Balance::Least
            || servers.iter().any(|server| server.weight != 1))
        .then(|| {
            Mutex::new(Scheduler {
                scores: vec![0; servers.len()],
                candidates: Vec::new(),
            })
        });
        let ready = if health.is_none() && scheduler.is_some() {
            (0..servers.len()).collect()
        } else {
            Vec::new()
        };
        Self {
            servers: servers.into_iter().map(Arc::new).collect(),
            health,
            ready: RwLock::new(ready),
            next: AtomicUsize::new(0),
            balance,
            scheduler,
        }
    }

    // Called while constructing a candidate, before routes refer to it.
    pub fn reuse(mut self, previous: Option<&Arc<Self>>) -> Arc<Self> {
        if let Some(old) = previous {
            if self.health == old.health
                && self.servers == old.servers
                && self.balance == old.balance
            {
                return Arc::clone(old);
            }
            let ready = old.ready.read().unwrap_or_else(|e| e.into_inner());
            for (i, server) in self.servers.iter_mut().enumerate() {
                let Some(j) = old
                    .servers
                    .iter()
                    .position(|old| old.same_transport(server))
                else {
                    continue;
                };
                if let Some(new) = Arc::get_mut(server) {
                    new.active = Arc::clone(&old.servers[j].active);
                }
                if self.health.is_some()
                    && self.health == old.health
                    && ready.binary_search(&j).is_ok()
                {
                    self.ready
                        .get_mut()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(i);
                }
            }
        }
        Arc::new(self)
    }

    pub fn total_servers(&self) -> usize {
        self.servers.len()
    }

    pub fn healthy_servers(&self) -> usize {
        if self.health.is_none() {
            return self.total_servers();
        }
        self.ready.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn select(&self) -> Option<Selection> {
        // Preserve the lock-free fast path for direct routes and plain pools.
        if self.health.is_none() && self.scheduler.is_none() {
            let index = match self.servers.len() {
                0 => return None,
                1 => 0,
                n => self.next.fetch_add(1, Ordering::Relaxed) % n,
            };
            return Some(self.lease(index));
        }
        let ready = self.ready.read().unwrap_or_else(|err| err.into_inner());
        if ready.is_empty() {
            return None;
        }
        if let Some(scheduler) = &self.scheduler {
            // Reserve before unlocking so simultaneous requests see each other.
            let mut state = scheduler.lock().unwrap_or_else(|err| err.into_inner());
            let index = self.schedule(&ready, &mut state);
            return Some(self.lease(index));
        }
        let index = self.next.fetch_add(1, Ordering::Relaxed) % ready.len();
        Some(self.lease(ready[index]))
    }

    fn lease(&self, index: usize) -> Selection {
        let server = Arc::clone(&self.servers[index]);
        let tracked = self.balance == Balance::Least;
        if tracked {
            server.active.fetch_add(1, Ordering::Relaxed);
        }
        Selection { server, tracked }
    }

    // Compare active / weight as integer ratios without rounding. Take each
    // load reading just once, as completed requests can release their leases.
    fn least_loaded(&self, ready: &[usize], candidates: &mut Vec<usize>) {
        candidates.clear();
        let mut best_load = usize::MAX as u128 + 1;
        let mut best_weight = 1;
        for &i in ready {
            let server = &self.servers[i];
            let load = server.active.load(Ordering::Relaxed) as u128;
            let weight = u128::from(server.weight);
            let current = load * best_weight;
            let previous = best_load * weight;
            if current > previous {
                continue;
            }
            if current < previous {
                candidates.clear();
                best_load = load;
                best_weight = weight;
            }
            candidates.push(i);
        }
    }

    // Only candidates receive round-robin credit. A busy server should not
    // monopolize the pool when its long-running stream eventually finishes.
    fn schedule(&self, ready: &[usize], state: &mut Scheduler) -> usize {
        let eligible = if self.balance == Balance::Least {
            self.least_loaded(ready, &mut state.candidates);
            &state.candidates[..]
        } else {
            ready
        };
        let mut best = eligible[0];
        let mut total = 0;
        for &i in eligible {
            let weight = i64::from(self.servers[i].weight);
            state.scores[i] += weight;
            total += weight;
            if state.scores[i] > state.scores[best] {
                best = i;
            }
        }
        state.scores[best] -= total;
        best
    }

    // Keep the configured order even when probes complete out of order.
    fn set_ready(&self, index: usize, healthy: bool) {
        let mut ready = self.ready.write().unwrap_or_else(|err| err.into_inner());
        match (ready.binary_search(&index), healthy) {
            (Err(pos), true) => ready.insert(pos, index),
            (Ok(pos), false) => {
                ready.remove(pos);
            }
            _ => return,
        }
        if let Some(scheduler) = &self.scheduler {
            scheduler
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .scores
                .fill(0);
        }
    }
}

impl HealthCheck {
    async fn probe(&self, connector: &Connector, server: &Upstream) -> Result<bool> {
        let mut peer = server.peer();
        // A probe should also detect changed certificates or a listener
        // that stopped accepting connections. Avoid sharing its H2 transport.
        peer.options.max_h2_streams = 1;
        let (mut session, _) = connector.get_http_session(&peer).await?;
        let mut request = RequestHeader::build("GET", self.path.as_bytes(), Some(2))?;
        if session.as_http2().is_some() {
            request.set_version(http::Version::HTTP_2);
            let Ok(uri) = http::Uri::builder()
                .scheme(if server.server_name.is_some() {
                    "https"
                } else {
                    "http"
                })
                .authority(server.host.as_str())
                .path_and_query(self.path.as_str())
                .build()
            else {
                return Ok(false);
            };
            request.set_uri(uri);
        } else {
            request.insert_header("Host", server.host.as_str())?;
            request.insert_header("Connection", "close")?;
        }
        session.write_request_header(Box::new(request)).await?;
        session.finish_request_body().await?;
        loop {
            session.read_response_header().await?;
            let Some(status) = session.response_header().map(|response| response.status) else {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(balance: Balance, weights: [u16; 2]) -> Pool {
        let servers = weights
            .into_iter()
            .enumerate()
            .map(|(i, w)| {
                let addr = SocketAddr::from(([127, 0, 0, 1], 8080 + i as u16));
                Upstream::new(addr, addr.to_string(), None, None, false, w)
            })
            .collect();
        Pool::with_balance(
            servers,
            Some(HealthCheck {
                path: "/ready".to_owned(),
                every: Duration::from_secs(5),
                timeout: Duration::from_secs(1),
            }),
            balance,
        )
    }

    #[test]
    fn both_policies_skip_unhealthy_nodes_and_resume_weighted_distribution() {
        for policy in [Balance::RoundRobin, Balance::Least] {
            let pool = pool(policy, [3, 1]);
            assert_eq!(pool.total_servers(), 2);
            assert_eq!(pool.healthy_servers(), 0);
            assert!(pool.select().is_none());
            pool.set_ready(1, true);
            assert_eq!(pool.healthy_servers(), 1);
            for _ in 0..10 {
                assert_eq!(pool.select().unwrap().addr.port(), 8081);
            }
            pool.set_ready(0, true);
            for _ in 0..2 {
                let ports: Vec<_> = (0..4).map(|_| pool.select().unwrap().addr.port()).collect();
                assert_eq!(ports, [8080, 8080, 8081, 8080]);
                pool.set_ready(0, false);
                assert_eq!(pool.select().unwrap().addr.port(), 8081);
                pool.set_ready(0, true);
            }
            pool.set_ready(1, false);
            pool.set_ready(0, false);
            assert!(pool.select().is_none());
        }
    }

    #[test]
    fn a_busy_server_does_not_build_up_tiebreak_credit() {
        let pool = pool(Balance::Least, [3, 1]);
        pool.set_ready(0, true);
        pool.set_ready(1, true);
        let busy = pool.select().unwrap();
        for _ in 0..100 {
            assert_eq!(pool.select().unwrap().addr.port(), 8081);
        }
        drop(busy);
        let first = (0..4)
            .filter(|_| pool.select().unwrap().addr.port() == 8080)
            .count();
        assert_eq!(first, 3);
    }

    #[test]
    fn least_connections_accounts_for_capacity_and_in_flight_requests_on_reload() {
        let old = Arc::new(pool(Balance::Least, [2, 1]));
        old.set_ready(0, true);
        old.set_ready(1, true);
        let first = old.select().unwrap();
        let second = old.select().unwrap();
        let third = old.select().unwrap();
        assert_eq!(
            [first.addr.port(), second.addr.port(), third.addr.port()],
            [8080, 8081, 8080]
        );
        let new = pool(Balance::Least, [1, 1]).reuse(Some(&old));
        assert_eq!(new.healthy_servers(), 2);
        assert_eq!(new.select().unwrap().addr.port(), 8081);
        drop((first, third));
        assert_eq!(new.select().unwrap().addr.port(), 8080);
        drop(second);
        assert!(
            new.servers
                .iter()
                .all(|server| server.active.load(Ordering::Relaxed) == 0)
        );
    }
}
