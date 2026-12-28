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
    pub fn record(&self, status: u16, elapsed: Duration) {
        if let Some(counter) = self.statuses.get(usize::from(status)) {
            counter.fetch_add(1, Relaxed);
        }
        let bucket = UPPER_MS.partition_point(|&ms| Duration::from_millis(ms) < elapsed);
        self.buckets[bucket].fetch_add(1, Relaxed);
        self.micros.fetch_add(elapsed.as_micros() as u64, Relaxed);
    }

    fn render(&self, config: &Config) -> String {
        let mut out = String::from("# TYPE plainroute_requests_total counter\n");
        for (i, counter) in self.statuses.iter().enumerate() {
            let n = counter.load(Relaxed);
            if n > 0 {
                let _ = writeln!(out, "plainroute_requests_total{{status=\"{i}\"}} {n}");
            }
        }
        let name = "plainroute_request_duration_seconds";
        let _ = writeln!(out, "# TYPE {name} histogram");
        let mut total = 0;
        for (i, counter) in self.buckets.iter().enumerate() {
            total += counter.load(Relaxed);
            let le = UPPER_MS
                .get(i)
                .map_or_else(|| "+Inf".to_owned(), |&ms| (ms as f64 / 1000.).to_string());
            let _ = writeln!(out, "{name}_bucket{{le=\"{le}\"}} {total}");
        }
        let _ = writeln!(
            out,
            "{name}_count {total}\n{name}_sum {:.6}",
            self.micros.load(Relaxed) as f64 / 1e6
        );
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
