use std::net::IpAddr;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use ipnet::IpNet;
use lru::LruCache;
use pingora::prelude::*;

#[derive(Debug, Default)]
pub struct Policy {
    allow: Vec<IpNet>,
    block: Vec<IpNet>,
    max_connections: Option<usize>,
    max_rate: Option<usize>,
    pub max_body: Option<usize>,
    active: Arc<AtomicUsize>,
    rates: Option<SharedRates>,
}

type SharedRates = Arc<Mutex<LruCache<IpAddr, Window>>>;

#[derive(Debug)]
struct Window {
    since: Instant,
    used: usize,
}

pub struct Permit(Arc<AtomicUsize>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn size(text: &str) -> Option<usize> {
    let n = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let scale = match text[n..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" | "kib" => 1024,
        "mb" | "mib" => 1024 * 1024,
        "gb" | "gib" => 1024 * 1024 * 1024,
        _ => return None,
    };
    text[..n].parse::<usize>().ok()?.checked_mul(scale)
}

impl Policy {
    pub fn parse(&mut self, parts: &[&str]) -> Result<(), &'static str> {
        let (limit, value) = match parts {
            ["allow" | "block", address] => {
                let net = address
                    .parse::<IpNet>()
                    .or_else(|_| address.parse::<IpAddr>().map(IpNet::from))
                    .map_err(|_| "expected an IP address or CIDR range")?;
                let net = if let IpNet::V6(v6) = net
                    && let Some(ip) = v6.addr().to_ipv4_mapped()
                {
                    let bits = v6
                        .prefix_len()
                        .checked_sub(96)
                        .ok_or("mapped IPv4 CIDR must use a prefix of at least 96")?;
                    IpNet::new(ip.into(), bits).map_err(|_| "invalid mapped IPv4 address")?
                } else {
                    net
                };
                if parts[0] == "block" {
                    self.block.push(net);
                } else {
                    self.allow.push(net);
                }
                return Ok(());
            }
            ["limit", "rate", v] => (
                &mut self.max_rate,
                v.strip_suffix("/s").and_then(|s| s.parse().ok()),
            ),
            ["limit", "connections", v] => (&mut self.max_connections, v.parse().ok()),
            ["limit", "body", v] => (&mut self.max_body, size(v)),
            _ => {
                return Err(
                    "expected limit rate 50/s, limit connections 500, limit body 8MB, allow IP or block IP",
                );
            }
        };
        if limit.is_some() {
            return Err("duplicate limit");
        }
        *limit = Some(
            value
                .filter(|v| *v > 0)
                .ok_or("expected a positive limit such as 50/s, 500 or 8MB")?,
        );
        Ok(())
    }

    pub fn inherit(&mut self, previous: Option<&Self>) {
        if let Some(old) = previous {
            self.active = Arc::clone(&old.active);
            if self.max_rate == old.max_rate {
                self.rates = old.rates.clone();
            }
        }
        if self.max_rate.is_some() && self.rates.is_none() {
            self.rates = Some(Arc::new(Mutex::new(LruCache::new(
                std::num::NonZeroUsize::new(65536).expect("positive capacity"),
            ))));
        }
    }

    pub fn connection(&self) -> Option<Permit> {
        let max = self.max_connections.unwrap_or(usize::MAX);
        self.active
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < max).then(|| n + 1)
            })
            .ok()?;
        Some(Permit(self.active.clone()))
    }

    pub fn count(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    fn permitted(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        !self.block.iter().any(|net| net.contains(&ip))
            && (self.allow.is_empty() || self.allow.iter().any(|net| net.contains(&ip)))
    }

    fn charge(&self, ip: IpAddr, now: Instant) -> bool {
        let (Some(limit), Some(rates)) = (self.max_rate, &self.rates) else {
            return true;
        };
        let mut rates = rates.lock().unwrap_or_else(|e| e.into_inner());
        let w = rates.get_or_insert_mut(ip.to_canonical(), || Window {
            since: now,
            used: 0,
        });
        if now.duration_since(w.since) >= Duration::from_secs(1) {
            *w = Window {
                since: now,
                used: 0,
            };
        }
        if w.used >= limit {
            return false;
        }
        w.used += 1;
        true
    }

    pub fn reject(&self, session: &Session, max_body: Option<usize>) -> Option<u16> {
        if !self.allow.is_empty() || !self.block.is_empty() || self.max_rate.is_some() {
            let Some(ip) = session
                .as_downstream()
                .client_addr()
                .and_then(|x| x.as_inet())
                .map(|x| x.ip())
            else {
                return Some(403);
            };
            if !self.permitted(ip) {
                return Some(403);
            }
            if !self.charge(ip, Instant::now()) {
                return Some(429);
            }
        }
        if let Some(max) = max_body
            && let Some(len) = session.req_header().headers.get("content-length")
            && len
                .to_str()
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .is_none_or(|n| n > max)
        {
            return Some(413);
        }
        None
    }

    pub fn check_chunk(max_body: Option<usize>, used: &mut usize, bytes: usize) -> Result<()> {
        if let Some(max) = max_body {
            *used = used
                .checked_add(bytes)
                .filter(|n| *n <= max)
                .ok_or_else(|| Error::explain(HTTPStatus(413), "request exceeds body limit"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn addresses_and_rate_windows() {
        let mut p = Policy::default();
        for parts in [
            &["allow", "::1"][..],
            &["allow", "10.0.0.0/8"],
            &["block", "10.2.0.0/16"],
            &["limit", "rate", "1/s"],
        ] {
            p.parse(parts).unwrap();
        }
        p.inherit(None);
        for (addr, ok) in [
            ("::1", true),
            ("10.1.1.1", true),
            ("::ffff:10.2.1.1", false),
            ("2001:db8::1", false),
        ] {
            assert_eq!(p.permitted(addr.parse().unwrap()), ok);
        }
        let now = Instant::now();
        let ip = "::1".parse().unwrap();
        assert!(p.charge(ip, now));
        let mut next = Policy::default();
        next.parse(&["limit", "rate", "1/s"]).unwrap();
        next.inherit(Some(&p));
        assert!(!next.charge(ip, now));
        assert!(!p.charge(ip, now + Duration::from_millis(999)));
        assert!(p.charge(ip, now + Duration::from_secs(1)));
    }
    #[test]
    fn mapped_block_also_denies_canonical_peer() {
        let mut policy = Policy::default();
        policy.parse(&["block", "::ffff:127.0.0.1/120"]).unwrap();
        assert!(!policy.permitted("127.0.0.10".parse().unwrap()));
        assert!(policy.permitted("127.0.1.1".parse().unwrap()));
    }

    #[test]
    fn rejects_invalid_and_duplicate_limits() {
        for value in [
            "limit body 0",
            "limit body 2TB",
            "limit rate 1",
            "limit connections 0",
            "block x",
            "allow 10.1.0.0/49",
        ] {
            assert!(
                Policy::default()
                    .parse(&value.split_whitespace().collect::<Vec<_>>())
                    .is_err()
            );
        }
        let mut p = Policy::default();
        p.parse(&["limit", "body", "1MB"]).unwrap();
        assert!(p.parse(&["limit", "body", "2MB"]).is_err());
        assert_eq!(p.max_body, Some(1048576));
    }
}
