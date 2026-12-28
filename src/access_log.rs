use std::cell::RefCell;
use std::fmt::{self, Write as _};
use std::io::{self, Write as _};
use std::net::SocketAddr;
use std::time::Duration;

use tokio::sync::oneshot;

const BATCH_BYTES: usize = 16 * 1024;

// Each worker runs requests and its flush timer on the same thread.
thread_local! {
    static LINES: RefCell<String> = RefCell::new(String::with_capacity(BATCH_BYTES));
}

pub struct Peer(pub Option<SocketAddr>);

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(addr) => addr.fmt(f),
            None => f.write_str("-"),
        }
    }
}

pub fn record(line: fmt::Arguments<'_>) {
    LINES.with_borrow_mut(|lines| {
        let _ = writeln!(lines, "{line}");
        if lines.len() >= BATCH_BYTES {
            flush(lines);
        }
    });
}

fn flush(lines: &mut String) {
    if !lines.is_empty() {
        if let Err(e) = io::stdout().lock().write_all(lines.as_bytes()) {
            eprintln!("access log write failed: {e}");
        }
        lines.clear();
    }
}

pub async fn flush_until(mut stop: oneshot::Receiver<()>) {
    let mut timer = tokio::time::interval(Duration::from_millis(100));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = timer.tick() => LINES.with_borrow_mut(flush),
        }
    }
    LINES.with_borrow_mut(flush);
}
