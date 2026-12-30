use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use crate::config::Config;
use pingora::http::ResponseHeader;
use pingora::prelude::*;

const UPPER_MS: [u64; 10] = [1, 5, 10, 25, 50, 100, 250, 500, 1000, 5000];

#[derive(Debug)]
pub struct Metrics {
    statuses: Box<[AtomicU64]>,
    buckets: [AtomicU64; UPPER_MS.len() + 1],
    micros: AtomicU64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            statuses: (0..1000).map(|_| AtomicU64::default()).collect(),
            buckets: Default::default(),
            micros: 0.into(),
        }
    }
}

impl Metrics {
    pub fn totals(&self) -> (u64, u64) {
        let mut requests = 0;
        let mut errors = 0;
        for (code, v) in self.statuses.iter().enumerate() {
            let n = v.load(Relaxed);
            requests += n;
            if code == 0 || code >= 500 {
                errors += n;
            }
        }
        (requests, errors)
    }

    pub fn record(&self, status: u16, elapsed: Duration) {
        if let Some(counter) = self.statuses.get(usize::from(status)) {
            counter.fetch_add(1, Relaxed);
        }
        let bucket = UPPER_MS.partition_point(|&ms| Duration::from_millis(ms) < elapsed);
        self.buckets[bucket].fetch_add(1, Relaxed);
        self.micros.fetch_add(elapsed.as_micros() as u64, Relaxed);
    }

    fn counters(&self, out: &mut String, prefix: &str, labels: &str) {
        for (i, counter) in self.statuses.iter().enumerate() {
            let n = counter.load(Relaxed);
            if n > 0 {
                let _ = writeln!(out, "{prefix}_requests_total{{{labels}status=\"{i}\"}} {n}");
            }
        }
    }

    fn histogram(&self, out: &mut String, prefix: &str, labels: &str) {
        let name = format!("{prefix}_request_duration_seconds");
        let mut total = 0;
        for (i, counter) in self.buckets.iter().enumerate() {
            total += counter.load(Relaxed);
            let le = UPPER_MS
                .get(i)
                .map_or_else(|| "+Inf".to_owned(), |&ms| (ms as f64 / 1000.).to_string());
            let _ = writeln!(out, "{name}_bucket{{{labels}le=\"{le}\"}} {total}");
        }
        let suffix = if labels.is_empty() {
            String::new()
        } else {
            format!("{{{}}}", labels.trim_end_matches(','))
        };
        let _ = writeln!(
            out,
            "{name}_count{suffix} {total}\n{name}_sum{suffix} {:.6}",
            self.micros.load(Relaxed) as f64 / 1e6
        );
    }

    fn render(&self, config: &Config) -> String {
        let mut out = String::from("# TYPE plainroute_requests_total counter\n");
        self.counters(&mut out, "plainroute", "");
        out.push_str("# TYPE plainroute_request_duration_seconds histogram\n");
        self.histogram(&mut out, "plainroute", "");
        // Only emit bounded, configured site names, never the incoming Host.
        let sites: Vec<_> = config
            .sites
            .iter()
            .filter(|(k, s)| *k == &s.name)
            .filter_map(|(name, s)| s.metrics.as_ref().map(|m| (format!("site=\"{name}\","), m)))
            .collect();
        if !sites.is_empty() {
            out.push_str("# TYPE plainroute_site_requests_total counter\n");
            for (labels, site) in &sites {
                site.counters(&mut out, "plainroute_site", labels);
            }
            out.push_str("# TYPE plainroute_site_request_duration_seconds histogram\n");
            for (labels, site) in &sites {
                site.histogram(&mut out, "plainroute_site", labels);
            }
        }
        let _ = writeln!(
            out,
            "# TYPE plainroute_connections gauge\nplainroute_connections {}",
            config.policy.count()
        );
        out.push_str("# TYPE plainroute_upstreams gauge\n");
        for (name, pool) in &config.pools {
            let healthy = pool.healthy_servers();
            for (state, n) in [
                ("healthy", healthy),
                ("unhealthy", pool.total_servers().saturating_sub(healthy)),
            ] {
                let _ = writeln!(
                    out,
                    "plainroute_upstreams{{pool=\"{name}\",state=\"{state}\"}} {n}"
                );
            }
        }
        out
    }

    pub async fn serve(&self, config: &Config, session: &mut Session) -> Result<()> {
        if !matches!(session.req_header().method.as_str(), "GET" | "HEAD") {
            return crate::headers::error(session, 405).await;
        }
        let head = session.req_header().method == "HEAD";
        let body = self.render(config);
        let mut response = ResponseHeader::build(200, Some(3))?;
        response.insert_header("Content-Type", "text/plain; version=0.0.4; charset=utf-8")?;
        response.insert_header("Cache-Control", "no-store")?;
        response.set_content_length(body.len())?;
        session
            .write_response_header(Box::new(response), head)
            .await?;
        if !head {
            session.write_response_body(Some(body.into()), true).await?;
        }
        Ok(())
    }
}

pub async fn probe(session: &mut Session, ready: bool) -> Result<()> {
    if !matches!(session.req_header().method.as_str(), "GET" | "HEAD") {
        return crate::headers::error(session, 405).await;
    }
    let body = if ready { "ok\n" } else { "unavailable\n" };
    let head = session.req_header().method == "HEAD";
    let mut response = ResponseHeader::build(if ready { 200 } else { 503 }, Some(3))?;
    response.insert_header("Content-Type", "text/plain; charset=utf-8")?;
    response.insert_header("Cache-Control", "no-store")?;
    response.set_content_length(body.len())?;
    session
        .write_response_header(Box::new(response), head)
        .await?;
    if !head {
        session.write_response_body(Some(body.into()), true).await?;
    }
    Ok(())
}
