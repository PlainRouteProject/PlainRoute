use std::net::IpAddr;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use crate::admission::{self, Ingress, SiteConnections, Slot};
use ipnet::IpNet;
use lru::LruCache;
use pingora::prelude::*;

#[derive(Debug, Default)]
pub struct Policy {
    allow: Vec<IpNet>,
    block: Vec<IpNet>,
    max_connections: Option<usize>,
    max_rate: Option<usize>,
    trusted: Vec<IpNet>,
    real_ip: Option<&'static str>,
    ingress: Ingress,
    max_requests: Option<usize>,
    max_memory: Option<usize>,
    requests: Arc<AtomicUsize>,
    sockets: Option<Arc<Mutex<SiteConnections>>>,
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

pub struct Permit {
    _slot: Slot,
    pub ingress: Ingress,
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
            ["allow" | "block" | "trusted_proxy", address] => {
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
                match parts[0] {
                    "trusted_proxy" => self.trusted.push(net),
                    "block" => self.block.push(net),
                    _ => self.allow.push(net),
                }
                return Ok(());
            }
            ["real_ip", header] => {
                if self.real_ip.is_some() {
                    return Err("duplicate real_ip");
                }
                self.real_ip = Some(if header.eq_ignore_ascii_case("x-forwarded-for") {
                    "x-forwarded-for"
                } else if header.eq_ignore_ascii_case("x-real-ip") {
                    "x-real-ip"
                } else {
                    return Err("expected real_ip X-Forwarded-For or real_ip X-Real-IP");
                });
                return Ok(());
            }
            ["timeout", kind @ ("header" | "keepalive"), value] => {
                let field = if *kind == "header" {
                    &mut self.ingress.header
                } else {
                    &mut self.ingress.keepalive
                };
                if field.is_some() {
                    return Err("duplicate timeout");
                }
                let duration = crate::config::parse_duration(value, "timeout")
                    .map_err(|_| "expected a positive timeout such as 500ms or 5s")?;
                if duration > Duration::from_secs(86400) {
                    return Err("header and keepalive timeouts cannot exceed 86400s");
                }
                *field = Some(duration);
                return Ok(());
            }
            ["limit", "rate", v] => (
                &mut self.max_rate,
                v.strip_suffix("/s").and_then(|s| s.parse().ok()),
            ),
            ["limit", "connections", v] => (&mut self.max_connections, v.parse().ok()),
            ["limit", "body", v] => (&mut self.max_body, size(v)),
            ["limit", "header", v] => (&mut self.ingress.max_header, size(v)),
            ["limit", "memory", v] => (&mut self.max_memory, size(v)),
            ["limit", "requests", v] => (&mut self.max_requests, v.parse().ok()),
            _ => {
                return Err(
                    "expected limit rate, connections, requests, memory, header, body, allow IP, block IP, trusted_proxy IP or real_ip header",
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

    pub fn validate(&self) -> Result<(), String> {
        if self.real_ip.is_some() && self.trusted.is_empty() {
            return Err("real_ip requires at least one trusted_proxy".into());
        }
        if self.max_memory.is_some() {
            admission::validate_memory()?;
        }
        Ok(())
    }

    pub fn real_ip_enabled(&self) -> bool {
        !self.trusted.is_empty()
    }

    fn trusted(&self, ip: IpAddr) -> bool {
        self.trusted.iter().any(|net| net.contains(&ip))
    }

    fn client(&self, direct: IpAddr, headers: &http::HeaderMap) -> Option<IpAddr> {
        let mut current = direct.to_canonical();
        if !self.trusted(current) {
            return Some(current);
        }
        let name = self.real_ip.unwrap_or("x-forwarded-for");
        let fields = headers.get_all(name);
        if name == "x-real-ip" {
            let mut values = fields.iter();
            let Some(value) = values.next() else {
                return Some(current);
            };
            if values.next().is_some() {
                return None;
            }
            return Some(
                value
                    .to_str()
                    .ok()?
                    .trim()
                    .parse::<IpAddr>()
                    .ok()?
                    .to_canonical(),
            );
        }
        // Each proxy vouches only for the address immediately to its left.
        // Never consult fields beyond the first untrusted hop.
        for value in fields.iter().rev() {
            for hop in value.to_str().ok()?.rsplit(',') {
                current = hop.trim().parse::<IpAddr>().ok()?.to_canonical();
                if !self.trusted(current) {
                    return Some(current);
                }
            }
        }
        Some(current)
    }

    pub fn inherit(&mut self, previous: Option<&Self>) {
        if let Some(old) = previous {
            self.active = Arc::clone(&old.active);
            self.requests = Arc::clone(&old.requests);
            self.sockets = old.sockets.clone();
            if self.max_rate == old.max_rate {
                self.rates = old.rates.clone();
            }
        }
        if self.max_connections.is_some() && self.sockets.is_none() {
            self.sockets = Some(Arc::default());
        }
        if self.max_rate.is_some() && self.rates.is_none() {
            self.rates = Some(Arc::new(Mutex::new(LruCache::new(
                std::num::NonZeroUsize::new(65536).expect("positive capacity"),
            ))));
        }
    }

    pub fn connection(&self) -> Option<Permit> {
        let max = self.max_connections.unwrap_or(usize::MAX);
        Some(Permit {
            _slot: Slot::acquire(&self.active, max)?,
            ingress: self.ingress,
        })
    }

    fn site_available(&self, session: &Session) -> bool {
        let Some(max) = self.max_connections else {
            return true;
        };
        let Some(socket) = session.digest().and_then(|d| d.socket_digest.as_ref()) else {
            return false;
        };
        self.sockets.as_ref().is_some_and(|sockets| {
            sockets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .admit(socket, max)
        })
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

    pub fn reject(
        &self,
        session: &Session,
        max_body: Option<usize>,
        site: Option<&Self>,
        request: &mut admission::Request,
    ) -> Option<u16> {
        let peer = session
            .as_downstream()
            .client_addr()
            .and_then(|x| x.as_inet())
            .map(|x| x.ip().to_canonical());
        request.client = peer;
        if self
            .ingress
            .max_header
            .is_some_and(|max| session.as_downstream().to_h1_raw().len() > max)
        {
            return Some(431);
        }
        if self.real_ip_enabled()
            && let Some(direct) = peer
        {
            let Some(client) = self.client(direct, &session.req_header().headers) else {
                return Some(400);
            };
            request.client = Some(client);
        }
        if (!self.allow.is_empty() || !self.block.is_empty())
            && !request.client.is_some_and(|ip| self.permitted(ip))
        {
            return Some(403);
        }
        if self.max_memory.is_some_and(admission::overloaded) {
            return Some(503);
        }
        if let Some(max) = self.max_requests {
            request.permit = Slot::acquire(&self.requests, max);
            if request.permit.is_none() {
                return Some(503);
            }
        }
        if site.is_some_and(|p| !p.site_available(session)) {
            return Some(503);
        }
        if self.max_rate.is_some() || site.is_some_and(|p| p.max_rate.is_some()) {
            let Some(ip) = request.client else {
                return Some(403);
            };
            let now = Instant::now();
            if !self.charge(ip, now) || site.is_some_and(|p| !p.charge(ip, now)) {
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
    fn trust_chain_stops_at_first_untrusted_hop() {
        let direct = "::ffff:127.0.0.1".parse().unwrap();
        let mut policy = Policy::default();
        let mut headers = http::HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            "invalid, ::ffff:192.0.2.1".parse().unwrap(),
        );
        headers.append("x-forwarded-for", "2001:db8::1".parse().unwrap());
        assert_eq!(
            policy.client(direct, &headers),
            Some("127.0.0.1".parse().unwrap())
        );
        policy.parse(&["trusted_proxy", "127.0.0.0/8"]).unwrap();
        assert_eq!(
            policy.client(direct, &headers),
            Some("2001:db8::1".parse().unwrap())
        );
        policy.parse(&["trusted_proxy", "2001:db8::/32"]).unwrap();
        assert_eq!(
            policy.client(direct, &headers),
            Some("192.0.2.1".parse().unwrap())
        );
        headers.append("x-forwarded-for", "10.0.0.1,".parse().unwrap());
        assert_eq!(policy.client(direct, &headers), None);
    }

    #[test]
    fn real_ip_requires_explicit_trust_and_an_unambiguous_header() {
        let mut policy = Policy::default();
        policy.parse(&["real_ip", "X-Real-IP"]).unwrap();
        assert!(policy.validate().is_err());
        assert!(policy.parse(&["real_ip", "X-Forwarded-For"]).is_err());
        policy.parse(&["trusted_proxy", "127.0.0.1"]).unwrap();
        policy.validate().unwrap();
        let direct = "127.0.0.1".parse().unwrap();
        let mut fields = http::HeaderMap::new();
        assert_eq!(policy.client(direct, &fields), Some(direct));
        for _ in 0..2 {
            fields.append("x-real-ip", "192.0.2.1".parse().unwrap());
        }
        assert_eq!(policy.client(direct, &fields), None);
    }

    #[test]
    fn rejects_invalid_and_duplicate_limits() {
        for value in [
            "limit body 0",
            "limit memory 0MB",
            "limit header 0",
            "limit requests -2",
            "trusted_proxy host.example",
            "real_ip Authorization",
            "timeout header 0s",
            "timeout keepalive 200000s",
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
