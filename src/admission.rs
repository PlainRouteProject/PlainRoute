//! Request and connection lifetimes used by the shared admission policy.
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use pingora::protocols::SocketDigest;

/// Transport settings are fixed at accept time, including across reloads.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ingress {
    pub max_header: Option<usize>,
    pub header: Option<Duration>,
    pub keepalive: Option<Duration>,
}

impl Ingress {
    pub fn enabled(self) -> bool {
        self.max_header.is_some() || self.header.is_some() || self.keepalive.is_some()
    }

    pub fn max_fields(self) -> u32 {
        self.max_header.unwrap_or(65536).min(65536) as u32
    }
}

#[derive(Default)]
pub struct Request {
    pub client: Option<IpAddr>,
    pub permit: Option<Slot>,
}

/// A slot is released on response completion, error or cancellation.
pub struct Slot(Arc<AtomicUsize>);

impl Slot {
    pub fn acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < limit).then(|| n + 1)
            })
            .ok()?;
        Some(Self(counter.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Pingora shares one socket digest across sequential requests and parallel
/// streams. A weak reference neither keeps a connection open nor permits its
/// allocation address to be recycled until the entry is removed.
#[derive(Debug, Default)]
pub struct SiteConnections {
    sockets: HashMap<usize, Weak<SocketDigest>>,
    last_sweep: Option<Instant>,
}

impl SiteConnections {
    pub fn admit(&mut self, socket: &Arc<SocketDigest>, max: usize) -> bool {
        let key = Arc::as_ptr(socket) as usize;
        if self.sockets.contains_key(&key) {
            return true;
        }

        // Bound both map size and work under sustained overload. A connection
        // released while at capacity may wait one sweep period for readmission.
        if self.sockets.len() >= max
            && self
                .last_sweep
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(25))
        {
            self.last_sweep = Some(Instant::now());
            self.sockets.retain(|_, entry| entry.strong_count() > 0);
        }
        if self.sockets.len() >= max {
            return false;
        }
        self.sockets.insert(key, Arc::downgrade(socket));
        true
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn resident_bytes() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let rss = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    rss.trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<usize>()
        .ok()?
        .checked_mul(1024)
}

#[cfg(windows)]
pub(crate) fn resident_bytes() -> Option<usize> {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut usage = PROCESS_MEMORY_COUNTERS {
        cb: size,
        ..Default::default()
    };
    // SAFETY: the pseudo-handle is valid for this process and requires no close.
    // The exclusive output buffer has exactly the type and length requested.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut usage, size) };
    (ok != 0).then_some(usage.WorkingSetSize)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) fn resident_bytes() -> Option<usize> {
    None
}

pub fn validate_memory() -> Result<(), &'static str> {
    resident_bytes()
        .map(|_| ())
        .ok_or("limit memory requires a readable process working set on Linux or Windows")
}

pub fn overloaded(limit: usize) -> bool {
    // All workers, listeners and config generations share one process sample.
    // A failed refresh sheds load conservatively until the next sample.
    static SAMPLE: Mutex<Option<(Instant, usize)>> = Mutex::new(None);
    let mut sample = SAMPLE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, bytes)) = *sample
        && at.elapsed() < Duration::from_millis(100)
    {
        return bytes >= limit;
    }
    let bytes = resident_bytes().unwrap_or(usize::MAX);
    *sample = Some((Instant::now(), bytes));
    bytes >= limit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn memory_budget_uses_process_bytes() {
        assert!(resident_bytes().unwrap() > 1024);
        assert!(overloaded(1));
        assert!(!overloaded(usize::MAX));
    }

    #[test]
    fn permits_release_capacity_on_drop() {
        let count = Arc::new(AtomicUsize::new(0));
        let slot = Slot::acquire(&count, 1).unwrap();
        assert!(Slot::acquire(&count, 1).is_none());
        drop(slot);
        assert!(Slot::acquire(&count, 1).is_some());
        assert_eq!(count.load(Ordering::Relaxed), 0);
    }
}
