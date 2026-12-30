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

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

#[derive(Debug, Default)]
pub struct Settings {
    pub logs: Logs,
    format: Option<Format>,
    rotation: Option<Rotation>,
    id: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
struct Rotation {
    bytes: u64,
    keep: usize,
}

#[derive(Debug)]
enum Format {
    Text,
    Json,
    Off,
    Fields(Vec<String>),
}

impl Settings {
    pub fn parse(&mut self, parts: &[&str], dir: &Path) -> Result<(), String> {
        match parts {
            ["access_log" | "error_log", path] => self.logs.configure(parts[0], path, dir)?,
            ["request_id", mode @ ("on" | "off")] if self.id.is_none() => {
                self.id = Some(*mode == "on")
            }
            ["log_rotate", limit, "keep", count] if self.rotation.is_none() => {
                let bytes = crate::policy::size(limit)
                    .filter(|n| *n > 0)
                    .ok_or("expected log_rotate 10MiB keep 5")? as u64;
                let keep = count
                    .parse()
                    .ok()
                    .filter(|n| (1..=100).contains(n))
                    .ok_or("keep must be 1..100")?;
                self.rotation = Some(Rotation { bytes, keep });
            }
            ["log_format", fields @ ..] if !fields.is_empty() && self.format.is_none() => {
                self.format = Some(match fields {
                    ["text"] => Format::Text,
                    ["json"] => Format::Json,
                    ["off"] => Format::Off,
                    fields
                        if fields.len() <= 16
                            && fields.iter().all(|f| {
                                matches!(
                                    *f,
                                    "timestamp_ms"
                                        | "request_id"
                                        | "method"
                                        | "host"
                                        | "path"
                                        | "status"
                                        | "duration_ms"
                                        | "client"
                                        | "upstream"
                                        | "error"
                                        | "site"
                                )
                            }) =>
                    {
                        Format::Fields(fields.iter().map(|f| f.to_string()).collect())
                    }
                    _ => {
                        return Err(
                            "expected log_format text, json, off or a list of supported fields"
                                .into(),
                        );
                    }
                });
            }
            _ => return Err(format!("invalid or duplicate {}", parts[0])),
        }
        Ok(())
    }

    pub fn validate<'a>(&'a self, sites: impl Iterator<Item = &'a Logs>) -> Result<(), String> {
        let Some(rotation) = self.rotation else {
            return Ok(());
        };
        let destinations = std::iter::once(&self.logs)
            .chain(sites)
            .flat_map(|logs| [logs.access.as_ref(), logs.error.as_ref()])
            .flatten();
        let mut paths = std::collections::HashSet::new();
        for dest in destinations {
            let path = normalized(&dest.path)
                .map_err(|e| format!("cannot resolve {}: {e}", dest.path.display()))?;
            #[cfg(windows)]
            let path = PathBuf::from(path.to_string_lossy().to_lowercase());
            paths.insert(path);
        }
        for path in &paths {
            if let Some(n) = path
                .extension()
                .and_then(|e| e.to_str())
                .and_then(|e| e.parse::<usize>().ok())
                && (1..=rotation.keep).contains(&n)
                && paths.contains(&path.with_extension(""))
            {
                return Err(format!(
                    "log file conflicts with a rotated backup: {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    pub fn request_id(&self) -> bool {
        self.id.unwrap_or(false)
    }

    pub async fn emit(&self, site: Option<&Logs>, event: Event<'_>, failed: bool) {
        let access = site
            .and_then(|s| s.access.as_ref())
            .or(self.logs.access.as_ref());
        let error = site
            .and_then(|s| s.error.as_ref())
            .or(self.logs.error.as_ref())
            .filter(|_| failed);
        let format = self.format.as_ref().unwrap_or(&Format::Text);
        if matches!(format, Format::Off) && error.is_none() {
            return;
        }
        if access.is_none()
            && error.is_none()
            && matches!(format, Format::Text)
            && event.id.is_none()
            && !event.real
        {
            LINES.with_borrow_mut(|lines| {
                event.append_text(lines);
                if lines.len() >= BATCH_BYTES {
                    flush(lines)
                }
            });
            return;
        }
        let line = event.render(format);
        if access.is_none() && !matches!(format, Format::Off) {
            record(format_args!("{line}"));
        }
        let access = access
            .filter(|_| !matches!(format, Format::Off))
            .and_then(Destination::sink);
        let error = error.and_then(Destination::sink);
        if access.is_none() && error.is_none() {
            return;
        }
        let rotation = self.rotation;
        let prefix = if matches!(format, Format::Text | Format::Off) {
            "error "
        } else {
            ""
        };
        let result = tokio::task::spawn_blocking(move || {
            for (file, prefix) in [(access, ""), (error, prefix)] {
                if let Some(file) = file
                    && let Err(e) = file.write(&format!("{prefix}{line}\n"), rotation)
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

pub struct Event<'a> {
    pub method: &'a str,
    pub host: &'a str,
    pub path: &'a str,
    pub site: &'a str,
    pub status: u16,
    pub upstream: Option<SocketAddr>,
    pub elapsed: Duration,
    pub error: &'a str,
    pub client: Option<std::net::IpAddr>,
    pub id: Option<&'a str>,
    pub real: bool,
}
impl Event<'_> {
    // Default access logs are written directly into the worker's batch. Keep
    // Debug escaping for untrusted strings and reuse IP formatting on keepalive.
    fn append_text(&self, out: &mut String) {
        thread_local! {
            static LAST_PEER: RefCell<(Option<SocketAddr>,String)> = const {RefCell::new((None,String::new()))};
        }
        let mut number = itoa::Buffer::new();
        out.push_str("access method=");
        out.push_str(self.method);
        let _ = write!(out, " host={:?} path={:?} status=", self.host, self.path);
        out.push_str(number.format(self.status));
        out.push_str(" upstream=");
        if let Some(addr) = self.upstream {
            LAST_PEER.with_borrow_mut(|(last, text)| {
                if *last != Some(addr) {
                    *last = Some(addr);
                    text.clear();
                    let _ = write!(text, "{addr}");
                }
                out.push_str(text);
            });
        } else {
            out.push('-')
        }
        out.push_str(" duration_ms=");
        out.push_str(number.format(self.elapsed.as_millis()));
        out.push_str(" error=");
        out.push_str(self.error);
        out.push('\n');
    }

    fn render(&self, format: &Format) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let client = self.client.map_or_else(|| "-".into(), |ip| ip.to_string());
        let id = self.id.unwrap_or("-");
        let upstream = Peer(self.upstream);
        let ms = self.elapsed.as_millis() as u64;
        match format {
            Format::Text | Format::Off => format!(
                "access method={} host={:?} path={:?} status={} upstream={upstream} duration_ms={ms} error={} timestamp_ms={now} client={client} request_id={id}",
                self.method, self.host, self.path, self.status, self.error
            ),
            Format::Json => serde_json::json!({
                "timestamp_ms": now, "request_id": self.id, "method": self.method,
                "host": self.host, "path": self.path, "status": self.status, "duration_ms": ms,
                "client": client, "upstream": upstream.to_string(), "error": self.error, "site": self.site
            }).to_string(),
            Format::Fields(names) => {
                let mut out = String::new();
                for f in names {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    match f.as_str() {
                        "method" => out.push_str(self.method),
                        "host" => out.push_str(self.host),
                        "site" => out.push_str(self.site),
                        "path" => out.push_str(self.path),
                        "error" => out.push_str(self.error),
                        "request_id" => out.push_str(id),
                        "timestamp_ms" => out.push_str(&now.to_string()),
                        "status" => out.push_str(&self.status.to_string()),
                        "upstream" => out.push_str(&upstream.to_string()),
                        "duration_ms" => out.push_str(&ms.to_string()),
                        "client" => out.push_str(&client),
                        _ => unreachable!(),
                    }
                }
                out.replace(['\r', '\n', '\t'], "_")
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct Logs {
    access: Option<Destination>,
    error: Option<Destination>,
}
#[derive(Debug)]
struct Destination {
    path: PathBuf,
    live: OnceLock<Arc<Sink>>,
}
impl Destination {
    fn sink(&self) -> Option<Arc<Sink>> {
        self.live.get().cloned()
    }
}
#[derive(Debug)]
struct Sink {
    path: PathBuf,
    file: Mutex<(File, u64)>,
}

fn normalized(path: &Path) -> io::Result<PathBuf> {
    Ok(path
        .parent()
        .unwrap_or(Path::new("."))
        .canonicalize()?
        .join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?))
}

impl Sink {
    // All workers, aliases and overlapping reload generations serialize by path.
    fn open(path: &Path) -> io::Result<Arc<Self>> {
        static OPEN: OnceLock<Mutex<std::collections::HashMap<PathBuf, Weak<Sink>>>> =
            OnceLock::new();
        let mut sinks = OPEN
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sinks.retain(|_, s| s.strong_count() > 0);
        let path = normalized(path)?;
        if let Some(s) = sinks.get(&path).and_then(Weak::upgrade) {
            let mut guard = s.file.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Self::append(&path)?;
            drop(guard);
            return Ok(s);
        }
        let file = Mutex::new(Self::append(&path)?);
        let sink = Arc::new(Self {
            path: path.clone(),
            file,
        });
        sinks.insert(path, Arc::downgrade(&sink));
        Ok(sink)
    }
    fn append(path: &Path) -> io::Result<(File, u64)> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let len = file.metadata()?.len();
        Ok((file, len))
    }
    fn write(&self, line: &str, rotation: Option<Rotation>) -> io::Result<()> {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = line.len() as u64;
        if let Some(r) = rotation
            && guard.1 > 0
            && guard.1.saturating_add(bytes) > r.bytes
        {
            let suffix = |n: usize| {
                let mut p = self.path.as_os_str().to_owned();
                p.push(format!(".{n}"));
                PathBuf::from(p)
            };
            for i in (1..r.keep).rev() {
                match std::fs::rename(suffix(i), suffix(i + 1)) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    result => result?,
                }
            }
            std::fs::rename(&self.path, suffix(1))?;
            *guard = Self::append(&self.path)?;
        }
        guard.0.write_all(line.as_bytes())?;
        guard.1 += bytes;
        Ok(())
    }
}
impl Logs {
    pub fn configure(&mut self, kind: &str, value: &str, dir: &Path) -> Result<(), String> {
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
            live: OnceLock::new(),
        });
        Ok(())
    }
    pub fn open(&self) -> Result<(), String> {
        for dest in [&self.access, &self.error].into_iter().flatten() {
            if dest.live.get().is_none() {
                let file = Sink::open(&dest.path)
                    .map_err(|e| format!("cannot open log {}: {e}", dest.path.display()))?;
                let _ = dest.live.set(file);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_log_preserves_escaping_and_updates_cached_peer() {
        for upstream in [
            Some("[::1]:80".parse().unwrap()),
            None,
            Some("127.0.0.1:8000".parse().unwrap()),
        ] {
            let event = Event {
                method: "GET",
                host: "localhost",
                path: "/a\"b\nc",
                site: "-",
                status: 200,
                upstream,
                elapsed: Duration::from_millis(12),
                error: "-",
                client: None,
                id: None,
                real: false,
            };
            let mut line = String::new();
            event.append_text(&mut line);
            assert_eq!(
                line,
                format!(
                    "access method=GET host={:?} path={:?} status=200 upstream={} duration_ms=12 error=-\n",
                    event.host,
                    event.path,
                    Peer(upstream)
                )
            );
        }
    }
}
