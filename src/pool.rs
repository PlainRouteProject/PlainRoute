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
use pingora::prelude::{Error, ErrorSource, HttpPeer, RequestHeader, Result, Session};
use pingora::utils::tls::WrappedX509;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::resilience::{Circuit, Policy, Threshold, retryable};

#[derive(Debug, Clone)]
pub struct Upstream {
    pub addr: SocketAddr,
    pub host: String,
    pub host_header: http::HeaderValue,
    server_name: Option<String>,
    ca: Option<Arc<[WrappedX509]>>,
    h2: bool,
    weight: u16,
    group_key: u64,
    active: Arc<AtomicUsize>,
    circuit: Option<Arc<Circuit>>,
}

impl Upstream {
    pub fn new(
        addr: SocketAddr,
        host: String,
        server_name: Option<String>,
        ca: Option<Arc<[WrappedX509]>>,
        h2: bool,
        weight: u16,
    ) -> std::result::Result<Self, String> {
        let host_header = http::HeaderValue::try_from(host.as_str())
            .map_err(|_| "invalid upstream host header".to_owned())?;
        // Pingora's connection pool key does not include per-peer roots or ALPN.
        // Never reuse a connection authenticated with a different trust policy.
        let mut group = DefaultHasher::new();
        host.hash(&mut group);
        h2.hash(&mut group);
        for cert in ca.iter().flat_map(|certs| certs.iter()) {
            cert.borrow_raw_cert().hash(&mut group);
        }
        Ok(Self {
            addr,
            host,
            host_header,
            server_name,
            ca,
            h2,
            weight,
            group_key: group.finish(),
            active: Arc::default(),
            circuit: None,
        })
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

#[derive(Debug, Clone, PartialEq, Eq)]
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
    trial: Option<(Threshold, u64)>,
    attempts: Option<Box<Attempts>>,
}

struct Attempts {
    pool: Arc<Pool>,
    tried: Vec<usize>,
}

impl Selection {
    fn report(&mut self, success: Option<bool>) {
        if let Some((threshold, epoch)) = self.trial.take()
            && let Some(circuit) = &self.server.circuit
        {
            circuit.finish(epoch, threshold, success);
        }
    }

    pub fn finish(&mut self, status: u16, error: Option<&Error>) {
        if self.trial.is_none() {
            return;
        }
        let result = match error {
            Some(e) if *e.esource() == ErrorSource::Upstream => Some(false),
            Some(_) => None,
            None if status > 0 => Some(status < 500),
            None => None,
        };
        self.report(result);
    }

    /// This hook runs only before Pingora has acquired an upstream session.
    pub fn connect_failed(&mut self, session: &mut Session, error: &Error) -> bool {
        self.report(Some(false));
        let Some(mut attempts) = self.attempts.take() else {
            return false;
        };
        if attempts.tried.len() > usize::from(attempts.pool.policy.retries)
            || !retryable(session, error)
        {
            return false;
        }
        let Some((mut selected, index)) = attempts.pool.pick(&attempts.tried) else {
            return false;
        };
        attempts.tried.push(index);
        selected.attempts = Some(attempts);
        *self = selected;
        true
    }
}

impl Deref for Selection {
    type Target = Upstream;
    fn deref(&self) -> &Self::Target {
        &self.server
    }
}

impl Drop for Selection {
    fn drop(&mut self) {
        self.report(None);
        if self.tracked {
            self.server.active.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[derive(Debug)]
pub struct Pool {
    discovery: Option<Box<Discovery>>,
    servers: Vec<Arc<Upstream>>,
    health: Option<HealthCheck>,
    ready: RwLock<Ready>,
    policy: Policy,
    next: AtomicUsize,
    balance: Balance,
    scheduler: Option<Mutex<Scheduler>>,
}

#[derive(Debug, Default)]
struct Ready {
    indices: Vec<usize>,
    // Only store a replacement when DNS has actually changed. Existing leases
    // own their address, TLS settings and circuit until the request finishes.
    resolved: HashMap<usize, Arc<Upstream>>,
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
        let ready = if health.is_none() {
            (0..servers.len()).collect()
        } else {
            Vec::new()
        };
        Self {
            discovery: None,
            servers: servers.into_iter().map(Arc::new).collect(),
            health,
            ready: RwLock::new(Ready {
                indices: ready,
                ..Default::default()
            }),
            policy: Policy::default(),
            next: AtomicUsize::new(0),
            balance,
            scheduler,
        }
    }

    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        if policy.breaker.is_some() {
            for server in &mut self.servers {
                Arc::get_mut(server)
                    .expect("pool not yet published")
                    .circuit = Some(Arc::default());
            }
        }
        self
    }

    pub fn discovered(
        template: Upstream,
        every: Duration,
        docker: bool,
        health: Option<HealthCheck>,
        balance: Balance,
        policy: Policy,
    ) -> Self {
        let mut pool = Self::with_balance(Vec::new(), health, balance).with_policy(policy);
        pool.discovery = Some(Box::new(Discovery {
            template,
            every,
            docker,
            members: RwLock::new(Arc::new(Self::new(Vec::new(), None))),
        }));
        pool
    }

    // Called while constructing a candidate, before routes refer to it.
    pub fn reuse(mut self, previous: Option<&Arc<Self>>) -> Arc<Self> {
        if let Some(old) = previous {
            if let Some(d) = &self.discovery {
                if let Some(prev) = old
                    .discovery
                    .as_ref()
                    .filter(|prev| prev.template == d.template && prev.docker == d.docker)
                {
                    if prev.every == d.every
                        && old.policy == self.policy
                        && old.health == self.health
                        && old.balance == self.balance
                    {
                        return old.clone();
                    }
                    // Changing only scheduling settings must not drop every
                    // healthy backend while waiting for the first lookup.
                    let old_members = prev.snapshot();
                    let addresses = old_members.servers.iter().map(|s| s.addr).collect();
                    d.publish(&self, &old_members, addresses);
                }
                return Arc::new(self);
            }
            let ready = old.ready.read().unwrap_or_else(|e| e.into_inner());
            if self.policy == old.policy
                && ready.resolved.is_empty()
                && self.health == old.health
                && self.servers == old.servers
                && self.balance == old.balance
            {
                return Arc::clone(old);
            }
            for (i, server) in self.servers.iter_mut().enumerate() {
                let Some(j) = old.servers.iter().enumerate().position(|(idx, initial)| {
                    ready
                        .resolved
                        .get(&idx)
                        .unwrap_or(initial)
                        .same_transport(server)
                }) else {
                    continue;
                };
                if let Some(new) = Arc::get_mut(server) {
                    let current = ready.resolved.get(&j).unwrap_or(&old.servers[j]);
                    new.active = Arc::clone(&current.active);
                    if old.policy.breaker == self.policy.breaker {
                        new.circuit = current.circuit.clone();
                    }
                }
                if self.health.is_some()
                    && self.health == old.health
                    && ready.indices.binary_search(&j).is_ok()
                {
                    self.ready
                        .get_mut()
                        .unwrap_or_else(|e| e.into_inner())
                        .indices
                        .push(i);
                }
            }
        }
        Arc::new(self)
    }

    pub fn total_servers(&self) -> usize {
        if let Some(d) = &self.discovery {
            return d.snapshot().total_servers();
        }
        self.servers.len()
    }

    fn current<'a>(&'a self, ready: &'a Ready, i: usize) -> &'a Arc<Upstream> {
        ready.resolved.get(&i).unwrap_or(&self.servers[i])
    }

    fn available(&self, ready: &Ready, i: usize) -> bool {
        self.policy.breaker.is_none_or(|threshold| {
            self.current(ready, i)
                .circuit
                .as_ref()
                .is_some_and(|c| c.available(threshold))
        })
    }

    pub fn healthy_servers(&self) -> usize {
        if let Some(d) = &self.discovery {
            return d.snapshot().healthy_servers();
        }
        let ready = self.ready.read().unwrap_or_else(|e| e.into_inner());
        ready
            .indices
            .iter()
            .filter(|&&i| self.available(&ready, i))
            .count()
    }

    pub fn select(self: &Arc<Self>) -> Option<Selection> {
        if let Some(d) = &self.discovery {
            return d.snapshot().select();
        }
        let (mut lease, index) = self.pick(&[])?;
        if self.policy.retries > 0 && self.servers.len() > 1 {
            lease.attempts = Some(Box::new(Attempts {
                pool: Arc::clone(self),
                tried: vec![index],
            }));
        }
        Some(lease)
    }

    fn pick(&self, tried: &[usize]) -> Option<(Selection, usize)> {
        // Preserve the lock-free fast path for direct routes and plain pools.
        if self.health.is_none()
            && self.scheduler.is_none()
            && self.policy.breaker.is_none()
            && self.policy.dns_refresh.is_none()
            && tried.is_empty()
        {
            let index = match self.servers.len() {
                0 => return None,
                1 => 0,
                n => self.next.fetch_add(1, Ordering::Relaxed) % n,
            };
            return Some((self.lease(&self.servers[index])?, index));
        }
        let ready = self.ready.read().unwrap_or_else(|e| e.into_inner());
        let mut filtered = Vec::new();
        let indices = if self.policy.breaker.is_some() || !tried.is_empty() {
            filtered.extend(
                ready
                    .indices
                    .iter()
                    .copied()
                    .filter(|&i| !tried.contains(&i) && self.available(&ready, i)),
            );
            &filtered
        } else {
            &ready.indices
        };
        let mut candidates = indices.as_slice();
        let mut state = self
            .scheduler
            .as_ref()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()));
        while !candidates.is_empty() {
            let index = match &mut state {
                Some(s) => self.schedule(candidates, s),
                None => candidates[self.next.fetch_add(1, Ordering::Relaxed) % candidates.len()],
            };
            if let Some(lease) = self.lease(self.current(&ready, index)) {
                return Some((lease, index));
            }
            // A concurrent request claimed the half-open trial after the scan.
            filtered.retain(|i| *i != index);
            candidates = filtered.as_slice();
        }
        None
    }

    fn lease(&self, server: &Arc<Upstream>) -> Option<Selection> {
        let trial = match self.policy.breaker {
            Some(rule) => Some((rule, server.circuit.as_ref()?.begin(rule)?)),
            None => None,
        };
        let tracked = self.balance == Balance::Least;
        if tracked {
            server.active.fetch_add(1, Ordering::Relaxed);
        }
        Some(Selection {
            server: server.clone(),
            tracked,
            trial,
            attempts: None,
        })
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

    fn dns_target(&self, index: usize) -> Option<(String, Duration)> {
        let every = self.policy.dns_refresh?;
        let authority = self.servers[index]
            .host
            .parse::<http::uri::Authority>()
            .ok()?;
        let hostname = authority.host().trim_matches(['[', ']']);
        hostname
            .parse::<std::net::IpAddr>()
            .is_err()
            .then(|| (hostname.to_owned(), every))
    }

    fn snapshot(&self, index: usize) -> Arc<Upstream> {
        let ready = self.ready.read().unwrap_or_else(|e| e.into_inner());
        Arc::clone(self.current(&ready, index))
    }

    fn replace_address(&self, index: usize, addr: SocketAddr) {
        let mut ready = self.ready.write().unwrap_or_else(|e| e.into_inner());
        let mut replacement = (*self.servers[index]).clone();
        replacement.addr = addr;
        // A new address starts with its own passive health history. Active
        // probes must succeed at the new address before it can accept traffic.
        replacement.circuit = self.policy.breaker.map(|_| Arc::default());
        ready.resolved.insert(index, Arc::new(replacement));
        if self.health.is_some() {
            self.update_ready(&mut ready.indices, index, false);
        }
    }

    fn set_ready(&self, index: usize, healthy: bool) {
        let mut ready = self.ready.write().unwrap_or_else(|err| err.into_inner());
        self.update_ready(&mut ready.indices, index, healthy);
    }

    // Keep the configured order even when probes complete out of order.
    fn update_ready(&self, ready: &mut Vec<usize>, index: usize, healthy: bool) {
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

// A discovered pool owns a stable definition. Selection captures a complete
// member generation, so even retries never mix indices from two answers.
#[derive(Debug)]
struct Discovery {
    template: Upstream,
    every: Duration,
    docker: bool,
    members: RwLock<Arc<Pool>>,
}

impl Discovery {
    fn snapshot(&self) -> Arc<Pool> {
        self.members
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn reconcile(&self, pool: &Pool, addresses: Vec<SocketAddr>) -> Option<Arc<Pool>> {
        let old = self.snapshot();
        if old
            .servers
            .iter()
            .map(|s| s.addr)
            .eq(addresses.iter().copied())
        {
            return None;
        }
        Some(self.publish(pool, &old, addresses))
    }

    fn publish(&self, pool: &Pool, old: &Arc<Pool>, addresses: Vec<SocketAddr>) -> Arc<Pool> {
        let servers = addresses
            .into_iter()
            .map(|addr| {
                let mut s = self.template.clone();
                s.addr = addr;
                s.active = Arc::default();
                s
            })
            .collect();
        let new = Pool::with_balance(servers, pool.health.clone(), pool.balance)
            .with_policy(pool.policy)
            .reuse(Some(old));
        *self.members.write().unwrap_or_else(|e| e.into_inner()) = new.clone();
        new
    }

    fn update(
        &self,
        pool: &Pool,
        mut addresses: Vec<SocketAddr>,
        failures: &mut u8,
        name: &str,
    ) -> Option<Arc<Pool>> {
        addresses.sort_unstable();
        addresses.dedup();
        if addresses.is_empty() || addresses.len() > 256 {
            if *failures == 0 {
                eprintln!(
                    "discovery pool={name} server={} state=lookup_failed",
                    self.template.host
                );
            }
            *failures = failures.saturating_add(1);
            // After a service is scaled down the Docker resolver may return
            // NXDOMAIN, and the previous IP could be reassigned to a new service.
            if !self.docker || *failures < 3 {
                return None;
            }
            return self.reconcile(pool, Vec::new());
        }
        *failures = 0;
        self.reconcile(pool, addresses)
    }
}

async fn watch_members(pool: Arc<Pool>, name: String, connector: Arc<Connector>) {
    let Some(discovery) = &pool.discovery else {
        return;
    };
    let Ok(authority) = discovery.template.host.parse::<http::uri::Authority>() else {
        return;
    };
    let host = authority.host();
    let mut probes = probe_members(discovery.snapshot(), &name, &connector);
    let mut failures = 0;
    loop {
        // Use the system resolver, including Docker's embedded DNS on
        // user-defined networks. Keep at most one lookup outstanding.
        let addresses = tokio::net::lookup_host((host, discovery.template.addr.port()))
            .await
            .map(|result| {
                result
                    .filter(|a| !a.ip().is_unspecified() && !a.ip().is_multicast())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if let Some(snapshot) = discovery.update(&pool, addresses, &mut failures, &name) {
            eprintln!(
                "discovery pool={name} server={} members={}",
                discovery.template.host,
                snapshot.total_servers()
            );
            probes.shutdown().await;
            probes = probe_members(snapshot, &name, &connector);
        }
        sleep(discovery.every).await;
    }
}

fn probe_members(snapshot: Arc<Pool>, name: &str, connector: &Arc<Connector>) -> JoinSet<()> {
    let mut probes = JoinSet::new();
    if snapshot.health.is_some() {
        for index in 0..snapshot.servers.len() {
            let connector = connector.clone();
            let name = name.to_owned();
            let snapshot = snapshot.clone();
            probes.spawn(async move {
                probe_loop(
                    &snapshot,
                    index,
                    &name,
                    &snapshot.servers[index],
                    &connector,
                )
                .await;
            });
        }
    }
    probes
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
            request.insert_header("Host", server.host_header.clone())?;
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
            if (pool.health.is_none()
                && pool.policy.dns_refresh.is_none()
                && pool.discovery.is_none())
                || self.tasks.contains_key(name)
            {
                continue;
            }
            let mut checks = JoinSet::new();
            if pool.discovery.is_some() {
                checks.spawn(watch_members(
                    pool.clone(),
                    name.clone(),
                    self.connector.clone(),
                ));
            }
            for index in 0..pool.servers.len() {
                let dns = pool.dns_target(index);
                if pool.health.is_none() && dns.is_none() {
                    continue;
                }
                let pool = Arc::clone(pool);
                let name = name.clone();
                let connector = Arc::clone(&self.connector);
                checks.spawn(async move {
                    loop {
                        let server = pool.snapshot(index);
                        // Only one task publishes health for this member. A DNS
                        // change cancels any in-flight probe for its old address.
                        tokio::select! {
                            addr = next_address(&name, &server, dns.as_ref()) => {
                                pool.replace_address(index, addr);
                                eprintln!("dns pool={name} server={} address={addr}",server.host);
                            }
                            () = probe_loop(&pool, index, &name, &server, &connector) => break,
                        }
                    }
                });
            }
            self.tasks.insert(name.clone(), (Arc::clone(pool), checks));
        }
    }
}

async fn next_address(
    name: &str,
    server: &Upstream,
    target: Option<&(String, Duration)>,
) -> SocketAddr {
    let Some((host, every)) = target else {
        return std::future::pending().await;
    };
    let mut failed = false;
    loop {
        sleep(*every).await;
        // Limit this task to one outstanding OS resolver call. A slow or
        // failed lookup leaves both traffic and probes on the last address.
        let result = tokio::net::lookup_host((host.as_str(), server.addr.port())).await;
        match result.ok().and_then(|mut addresses| addresses.next()) {
            Some(addr) if addr != server.addr => return addr,
            Some(_) => failed = false,
            None if !failed => {
                eprintln!("dns pool={name} server={} state=lookup_failed", server.host);
                failed = true;
            }
            None => {}
        }
    }
}

async fn probe_loop(
    pool: &Pool,
    index: usize,
    name: &str,
    server: &Upstream,
    connector: &Connector,
) {
    let Some(check) = &pool.health else {
        return std::future::pending().await;
    };
    let mut previous = None;
    loop {
        let healthy = matches!(
            timeout(check.timeout, check.probe(connector, server)).await,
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
                Upstream::new(addr, addr.to_string(), None, None, false, w).unwrap()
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
    fn discovery_reconciles_members_without_resetting_survivors() {
        let template = Upstream::new(
            "0.0.0.0:443".parse().unwrap(),
            "api.test".into(),
            Some("api.test".into()),
            None,
            true,
            1,
        )
        .unwrap();
        let p = Arc::new(Pool::discovered(
            template,
            Duration::from_secs(5),
            true,
            pool(Balance::RoundRobin, [1, 1]).health,
            Balance::Least,
            Policy::default(),
        ));
        let d = p.discovery.as_ref().unwrap();
        let a = "127.0.0.1:443".parse().unwrap();
        let b = "127.0.0.2:443".parse().unwrap();
        let c = "127.0.0.3:443".parse().unwrap();
        let mut failures = 0;
        let old = d.update(&p, vec![a, b, b], &mut failures, "api").unwrap();
        assert_eq!(p.total_servers(), 2);
        assert!(p.select().is_none());
        old.set_ready(0, true);
        old.set_ready(1, true);
        let first = p.select().unwrap();
        let second = p.select().unwrap();
        assert_eq!(first.addr, a);
        assert_eq!(second.addr, b);
        assert!(!Arc::ptr_eq(&first.active, &second.active));
        assert!(d.update(&p, vec![b, a], &mut failures, "api").is_none());
        let next = d.update(&p, vec![b, c], &mut failures, "api").unwrap();
        assert_eq!(p.healthy_servers(), 1);
        assert_eq!(p.select().unwrap().addr, b);
        next.set_ready(1, true);
        let third = p.select().unwrap();
        assert_eq!(third.addr, c);
        assert_eq!(third.host, "api.test");
        assert_eq!(third.peer().sni, "api.test");
        assert_eq!(first.addr, a);
        let reloaded = Pool::discovered(
            d.template.clone(),
            Duration::from_secs(8),
            true,
            p.health.clone(),
            Balance::RoundRobin,
            p.policy,
        )
        .reuse(Some(&p));
        assert_eq!(reloaded.healthy_servers(), 2);
        let mut bad = 0;
        let dns = Pool::discovered(
            d.template.clone(),
            Duration::from_secs(8),
            false,
            None,
            Balance::RoundRobin,
            p.policy,
        )
        .reuse(Some(&p));
        assert_eq!(dns.total_servers(), 0);
        let dns_d = dns.discovery.as_ref().unwrap();
        dns_d.update(&dns, vec![c], &mut bad, "api").unwrap();
        for _ in 0..5 {
            assert!(dns_d.update(&dns, vec![], &mut bad, "api").is_none());
        }
        assert_eq!(dns.select().unwrap().addr, c);
        for _ in 0..2 {
            assert!(d.update(&p, vec![], &mut failures, "api").is_none());
        }
        assert_eq!(p.total_servers(), 2);
        d.update(&p, vec![], &mut failures, "api").unwrap();
        assert!(p.select().is_none());
        assert_eq!(p.total_servers(), 0);
        d.update(&p, vec![a], &mut failures, "api").unwrap();
        assert_eq!(failures, 0);
        assert_eq!(p.total_servers(), 1);
    }

    #[test]
    fn invalid_upstream_header_returns_an_error() {
        let addr = "127.0.0.1:8080".parse().unwrap();
        assert!(Upstream::new(addr, "bad\nhost".into(), None, None, false, 1).is_err());
    }

    #[test]
    fn dns_changes_replace_only_the_address_and_wait_for_active_checks() {
        let old = "127.0.0.1:8080".parse().unwrap();
        let new = "127.0.0.2:8080".parse().unwrap();
        let server = Upstream::new(
            old,
            "backend.test:8080".into(),
            Some("secure.test".into()),
            None,
            true,
            3,
        )
        .unwrap();
        let policy = Policy {
            dns_refresh: Some(Duration::from_secs(30)),
            breaker: Some(Threshold {
                failures: 1,
                cooldown: Duration::from_secs(30),
            }),
            ..Policy::default()
        };
        let pool = Arc::new(
            Pool::new(vec![server], pool(Balance::RoundRobin, [1, 1]).health).with_policy(policy),
        );
        assert_eq!(pool.dns_target(0).unwrap().0, "backend.test");
        pool.set_ready(0, true);
        let mut old_lease = pool.select().unwrap();
        pool.replace_address(0, new);
        assert!(pool.select().is_none());
        old_lease.finish(503, None);
        pool.set_ready(0, true);
        let current = pool.select().unwrap();
        assert_eq!(current.addr, new);
        assert_eq!(old_lease.addr, old);
        assert_eq!(current.server_name.as_deref(), Some("secure.test"));
        assert_eq!(current.host, "backend.test:8080");
        assert_eq!(current.host_header, "backend.test:8080");
        assert!(current.h2);
        assert_eq!(current.weight, 3);
        assert_eq!(current.group_key, old_lease.group_key);
        assert!(Arc::ptr_eq(&current.active, &old_lease.active));
    }

    #[tokio::test]
    async fn dns_refresh_updates_a_pool_without_active_probes() {
        let initial: SocketAddr = "192.0.2.1:8080".parse().unwrap();
        let server = Upstream::new(initial, "localhost:8080".into(), None, None, false, 1).unwrap();
        let pool = Arc::new(Pool::new(vec![server], None).with_policy(Policy {
            dns_refresh: Some(Duration::from_millis(100)),
            ..Policy::default()
        }));
        let mut checks = HealthChecks::new();
        checks.update(&HashMap::from([("api".into(), pool.clone())]));
        timeout(Duration::from_secs(5), async {
            while !pool.select().unwrap().addr.ip().is_loopback() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("localhost should be re-resolved by the background task");
        checks.update(&HashMap::new());
        assert!(checks.tasks.is_empty());
    }

    #[test]
    fn both_policies_skip_unhealthy_nodes_and_resume_weighted_distribution() {
        for policy in [Balance::RoundRobin, Balance::Least] {
            let pool = Arc::new(pool(policy, [3, 1]));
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
        let pool = Arc::new(pool(Balance::Least, [3, 1]));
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
