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

#[derive(Debug, Default)]
pub struct Logs {
    access: Option<Destination>,
    error: Option<Destination>,
}

#[derive(Debug)]
struct Destination {
    path: std::path::PathBuf,
    file: std::sync::OnceLock<std::sync::Arc<std::fs::File>>,
}

impl Logs {
    pub fn configure(
        &mut self,
        kind: &str,
        value: &str,
        dir: &std::path::Path,
    ) -> Result<(), String> {
        let target = if kind == "access_log" {
            &mut self.access
        } else {
            &mut self.error
        };
        if target.is_some() {
            return Err(format!("duplicate {kind}"));
        }
        let path = dir.join(value);
        if path.exists() && !path.is_file() {
            return Err(format!("expected a regular log file: {}", path.display()));
        }
        if path.parent().is_none_or(|p| !p.is_dir()) {
            return Err(format!("missing log directory for {}", path.display()));
        }
        *target = Some(Destination {
            path,
            file: Default::default(),
        });
        Ok(())
    }

    // check never creates files. Open destinations before a live configuration
    // can replace the old snapshot. Reopening on reload supports log rotation.
    pub fn open(&self) -> Result<(), String> {
        for dest in [&self.access, &self.error].into_iter().flatten() {
            if dest.file.get().is_none() {
                let file = std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&dest.path)
                    .map_err(|e| format!("cannot open log {}: {e}", dest.path.display()))?;
                let _ = dest.file.set(std::sync::Arc::new(file));
            }
        }
        Ok(())
    }

    pub fn has_files(&self) -> bool {
        self.access.is_some() || self.error.is_some()
    }

    pub async fn emit(&self, line: String, failed: bool) {
        if self.access.is_none() {
            record(format_args!("{line}"));
        }
        let access = self.access.as_ref().and_then(|d| d.file.get()).cloned();
        let error = self
            .error
            .as_ref()
            .filter(|_| failed)
            .and_then(|d| d.file.get())
            .cloned();
        if access.is_none() && error.is_none() {
            return;
        }
        let result = tokio::task::spawn_blocking(move || {
            for (file, prefix) in [(access, ""), (error, "error ")] {
                if let Some(file) = file
                    && let Err(e) = (&*file).write_all(format!("{prefix}{line}\n").as_bytes())
                {
                    eprintln!("site log write failed: {e}");
                }
            }
        })
        .await;
        if let Err(e) = result {
            eprintln!("site log task failed: {e}");
        }
    }
}
