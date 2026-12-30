//! Build a deterministic snapshot before parsing or comparing reload candidates.
//! Only includes are relative to the containing file. Route resources retain
//! the root config's base directory, even when supplied by a shared snippet.
use crate::config::Config;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_DEPTH: usize = 32;
const MAX_FILES: usize = 1024;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINES: usize = 100_000;

#[derive(Clone, PartialEq, Eq)]
struct Origin {
    file: Arc<PathBuf>,
    line: usize,
    interpolated: bool,
}

impl Origin {
    fn error(&self, cause: impl std::fmt::Display) -> String {
        format!("{}: line {}: {cause}", self.file.display(), self.line)
    }

    fn validation_error(&self, cause: impl std::fmt::Display) -> String {
        // Parser diagnostics can quote an invalid hostname, pool name, path or URL.
        if self.interpolated {
            self.error("invalid directive after environment expansion")
        } else {
            self.error(cause)
        }
    }
}

struct Line {
    origin: Origin,
    text: String,
}

#[derive(Default, Clone, PartialEq, Eq)]
pub struct Expanded {
    text: String,
    origins: Vec<Origin>,
}

impl Expanded {
    #[cfg(target_os = "linux")]
    pub fn fingerprint(&self) -> [u8; 32] {
        ring::digest::digest(&ring::digest::SHA256, self.text.as_bytes())
            .as_ref()
            .try_into()
            .unwrap()
    }

    pub fn load(&self, path: &Path, previous: Option<&Config>) -> Result<Config, String> {
        Config::load(&self.text, path, previous).map_err(|error| {
            if let Some((n, message)) = error.strip_prefix("line ").and_then(|s| s.split_once(": "))
                && let Some(src) = n
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| self.origins.get(i.checked_sub(1)?))
            {
                return src.validation_error(message);
            }
            error
        })
    }
}

/// Limit source bytes separately from expanded bytes. Shared with the offline importer.
#[derive(Default)]
pub(crate) struct Reader {
    bytes: usize,
    files: usize,
}

impl Reader {
    pub(crate) fn read(&mut self, path: &Path) -> Result<String, String> {
        self.files += 1;
        if self.files > MAX_FILES {
            return Err("configuration includes more than 1024 files".into());
        }
        let failure = |e| format!("cannot read {}: {e}", path.display());
        if !fs::metadata(path).map_err(failure)?.is_file() {
            return Err(format!("expected a regular file: {}", path.display()));
        }
        let mut text = String::new();
        fs::File::open(path)
            .map_err(failure)?
            .take((MAX_BYTES - self.bytes + 1) as u64)
            .read_to_string(&mut text)
            .map_err(failure)?;
        self.bytes += text.len();
        if self.bytes > MAX_BYTES {
            return Err("configuration exceeds 8 MiB".into());
        }
        Ok(text)
    }
}

// A '*' matches any run of characters in one filename, never a directory separator.
fn matches_pattern(pattern: &str, name: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return pattern == name;
    };
    let Some(mut name) = name.strip_prefix(prefix) else {
        return false;
    };
    for fragment in rest.split_inclusive('*') {
        if let Some(piece) = fragment.strip_suffix('*') {
            let Some((_, tail)) = name.split_once(piece) else {
                return false;
            };
            name = tail;
        } else {
            return name.ends_with(fragment);
        }
    }
    true
}

pub(crate) fn files(base: &Path, pattern: &str) -> Result<Vec<PathBuf>, String> {
    if !pattern.contains('*') {
        return Ok(vec![base.join(pattern)]);
    }
    let spec = Path::new(pattern);
    let parent = spec.parent().ok_or("include requires a filename")?;
    if parent.to_string_lossy().contains('*') {
        return Err("wildcards are allowed only in the include filename".into());
    }
    let name = spec
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid include filename")?;
    let dir = base.join(parent);
    let fail = |e| format!("cannot list {}: {e}", dir.display());
    let mut paths = Vec::new();
    for entry in fs::read_dir(&dir).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let filename = entry.file_name();
        let filename = filename
            .to_str()
            .ok_or("include contains a non-UTF-8 filename")?;
        if filename.starts_with('.') && !name.starts_with('.') {
            continue;
        }
        if matches_pattern(name, filename) {
            if paths.len() >= MAX_FILES {
                return Err("include matched too many files".into());
            }
            paths.push(entry.path());
        }
    }
    if paths.is_empty() {
        return Err(format!("include {pattern} matched no files"));
    }
    paths.sort();
    Ok(paths)
}

fn identifier(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn interpolate(mut line: &str) -> Result<String, String> {
    let mut result = String::new();
    while let Some((start, expr)) = line.split_once("${") {
        result.push_str(start);
        let (key, tail) = expr
            .split_once('}')
            .ok_or("unterminated environment variable")?;
        let (key, default) = key
            .split_once(":-")
            .map_or((key, None), |(k, v)| (k, Some(v)));
        if !identifier(key) {
            return Err("invalid environment variable name".into());
        }
        let value = match std::env::var(key) {
            Ok(v) if !v.is_empty() => v,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(format!("non-UTF-8 environment variable {key}"));
            }
            _ => default
                .ok_or_else(|| format!("missing environment variable {key}"))?
                .to_owned(),
        };
        if value.is_empty()
            || value.contains(['#', '{', '}'])
            || value.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(format!("invalid single-token value for {key}"));
        }
        result.push_str(&value);
        if result.len() > MAX_BYTES {
            return Err("environment expansion too large".into());
        }
        line = tail;
    }
    result.push_str(line);
    Ok(result)
}

#[derive(Default)]
struct Sources {
    reader: Reader,
    stack: Vec<PathBuf>,
    lines: Vec<Line>,
    bytes: usize,
}

impl Sources {
    fn include(&mut self, path: &Path, private_path: bool) -> Result<(), String> {
        if self.stack.len() >= MAX_DEPTH {
            return Err("include depth exceeds 32".into());
        }
        let source = path
            .canonicalize()
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if self.stack.contains(&source) {
            return Err("include cycle".into());
        }
        self.stack.push(source);
        let text = self.reader.read(path)?;
        let file = Arc::new(if private_path {
            PathBuf::from("<expanded include>")
        } else {
            path.to_path_buf()
        });
        for (index, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let origin = Origin {
                file: Arc::clone(&file),
                line: index + 1,
                interpolated: line.contains("${"),
            };
            if line
                .split_whitespace()
                .next()
                .is_some_and(|command| command.contains("${"))
            {
                return Err(
                    origin.error("environment variables are allowed only in directive arguments")
                );
            }
            let text = interpolate(line).map_err(|e| origin.error(e))?;
            self.bytes += text.len();
            if self.bytes > MAX_BYTES || self.lines.len() >= MAX_LINES {
                return Err(origin.error("configuration is too large"));
            }
            let mut words = text.split_whitespace();
            if words.next() == Some("include") {
                let spec = words
                    .next()
                    .filter(|_| words.next().is_none())
                    .ok_or_else(|| origin.error("expected include <path>"))?;
                let base = path.parent().unwrap_or_else(|| Path::new("."));
                for item in files(base, spec).map_err(|e| origin.validation_error(e))? {
                    self.include(&item, private_path || origin.interpolated)
                        .map_err(|e| origin.validation_error(e))?;
                }
            } else {
                self.lines.push(Line { origin, text });
            }
        }
        self.stack.pop();
        Ok(())
    }
}

#[derive(Default)]
struct Template<'a> {
    snippets: HashMap<&'a str, Vec<&'a Line>>,
    stack: Vec<&'a str>,
    output: Expanded,
    count: usize,
}

impl<'a> Template<'a> {
    fn expand(&mut self, lines: &[&'a Line]) -> Result<(), String> {
        for line in lines {
            self.count += 1;
            if self.count > MAX_LINES {
                return Err(line.origin.error("too many expanded directives"));
            }
            let mut words = line.text.split_whitespace();
            if words.next() == Some("use") {
                let name = words
                    .next()
                    .filter(|_| words.next().is_none())
                    .ok_or_else(|| line.origin.error("expected use <snippet>"))?;
                if self.stack.contains(&name) {
                    return Err(line.origin.error("snippet cycle"));
                }
                if self.stack.len() >= MAX_DEPTH {
                    return Err(line.origin.error("snippet depth exceeds 32"));
                }
                let content = self
                    .snippets
                    .get(name)
                    .ok_or_else(|| {
                        line.origin
                            .validation_error(format!("unknown snippet '{name}'"))
                    })?
                    .clone();
                self.stack.push(name);
                self.expand(&content)?;
                self.stack.pop();
            } else {
                if self.output.text.len() + line.text.len() + 1 > MAX_BYTES {
                    return Err(line.origin.error("expanded configuration exceeds 8 MiB"));
                }
                self.output.origins.push(line.origin.clone());
                self.output.text.push_str(&line.text);
                self.output.text.push('\n');
            }
        }
        Ok(())
    }
}

fn compile(lines: &[Line]) -> Result<Expanded, String> {
    let mut template = Template::default();
    let mut body = Vec::new();
    let mut lines = lines.iter();
    let mut depth = 0usize;
    while let Some(line) = lines.next() {
        let mut words = line.text.split_whitespace();
        if words.next() != Some("snippet") {
            if line.text == "}" {
                depth = depth.saturating_sub(1);
            }
            if line.text.split_whitespace().last() == Some("{") {
                depth += 1;
            }
            body.push(line);
            continue;
        }
        if depth > 0 {
            return Err(line.origin.error("snippets must be declared at top level"));
        }
        let Some(name) = words.next().filter(|name| {
            identifier(&name.replace('-', "_"))
                && words.next() == Some("{")
                && words.next().is_none()
        }) else {
            return Err(line.origin.error("expected snippet <name> {"));
        };
        let mut content = Vec::new();
        loop {
            let inner = lines
                .next()
                .ok_or_else(|| line.origin.error("unterminated snippet"))?;
            if inner.text == "}" {
                break;
            }
            if inner.text.split_whitespace().last() == Some("{") {
                return Err(inner
                    .origin
                    .error("nested blocks are not allowed in snippets"));
            }
            content.push(inner);
        }
        if content.is_empty() {
            return Err(line.origin.error("empty snippet"));
        }
        if template.snippets.insert(name, content).is_some() {
            return Err(line.origin.error("duplicate snippet"));
        }
    }
    template.expand(&body)?;
    Ok(template.output)
}

pub fn read(path: &Path) -> io::Result<Expanded> {
    let mut sources = Sources::default();
    sources.include(path, false).map_err(io::Error::other)?;
    compile(&sources.lines).map_err(io::Error::other)
}

pub async fn read_async(path: PathBuf) -> io::Result<Expanded> {
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::task::spawn_blocking(move || read(&path)),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "reading configuration timed out"))?
    .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn glob_and_mapping() {
        assert!(matches_pattern("*.conf", "a.conf"));
        assert!(!matches_pattern("a*a", "a"));
        assert!(matches_pattern("p*xy*.conf", "proxy1.conf"));
        assert!(!matches_pattern("p*xy*.conf", "py.conf"));
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("entry");
        fs::write(&f, "include *.conf\n").unwrap();
        fs::write(dir.path().join("z.conf"), "workers 1").unwrap();
        fs::write(dir.path().join("a.conf"), "# first\ncompress gzip\n").unwrap();
        let result = read(&f).unwrap();
        assert_eq!(result.text, "compress gzip\nworkers 1\n");
        assert_eq!(result.origins[0].line, 2);
    }
}
