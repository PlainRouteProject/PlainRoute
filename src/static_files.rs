use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::BytesMut;
use cap_std::fs::{Dir, OpenOptions};
use percent_encoding::percent_decode_str;
use pingora::http::ResponseHeader;
use pingora::prelude::*;
use tokio::io::AsyncReadExt;

use crate::content::{Content, Exchange};

const INDEX: &str = "index.html";
const CHUNK: u64 = 64 * 1024;

#[derive(Debug, Clone)]
pub struct Site {
    root: Arc<Dir>,
    spa: bool,
    indexes: Arc<[String]>,
}

struct Asset {
    file: std::fs::File,
    len: u64,
    mime: &'static str,
    modified: Option<std::time::SystemTime>,
    index: Option<usize>,
}

enum Lookup {
    File(Asset),
    AddSlash,
}

impl Site {
    pub fn open(path: &Path, options: &[&str]) -> Result<Self, String> {
        let (spa, names) = match options {
            [] | ["spa"] => (!options.is_empty(), &[INDEX][..]),
            ["index", names @ ..]
                if !names.is_empty()
                    && names.iter().all(|n| {
                        !n.starts_with('.')
                            && n.bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
                    }) =>
            {
                (false, names)
            }
            _ => return Err("expected static <directory> [spa | index <filename> ...]".into()),
        };
        // Only the configured root is opened with ambient filesystem access.
        let root = Dir::open_ambient_dir(path, cap_std::ambient_authority())
            .map_err(|e| format!("cannot open static root '{}': {e}", path.display()))?;
        let site = Self {
            root: Arc::new(root),
            spa,
            indexes: names.iter().map(|name| name.to_string()).collect(),
        };
        if spa {
            site.file(Path::new(INDEX)).map_err(|e| {
                format!(
                    "spa requires a readable {INDEX} in '{}': {e}",
                    path.display()
                )
            })?;
        }
        Ok(site)
    }

    pub async fn serve(
        &self,
        session: &mut Session,
        prefix: &str,
        content: &Content,
        https: bool,
    ) -> Result<()> {
        // A local response never reads or forwards a request body.
        if !session.as_downstream_mut().is_body_empty() {
            session.as_downstream_mut().set_keepalive(None);
        }
        let head = match session.req_header().method.as_str() {
            "HEAD" => true,
            "GET" => false,
            _ => return empty(session, 405).await,
        };
        let path = session.req_header().uri.path();
        let Some(relative) = relative_path(path, prefix) else {
            return empty(session, 404).await;
        };
        let trailing_slash = path.ends_with('/');
        let site = self.clone();
        let lookup = tokio::task::spawn_blocking(move || site.lookup(relative, trailing_slash))
            .await
            .map_err(|e| Error::because(InternalError, "static lookup failed", e))?;
        let asset = match lookup {
            Ok(Lookup::File(asset)) => asset,
            Ok(Lookup::AddSlash) => {
                // Use an origin-relative URL so relative links resolve under the directory.
                let mut location = format!("{path}/");
                if let Some(query) = session.req_header().uri.query() {
                    location.push('?');
                    location.push_str(query);
                }
                let mut response = ResponseHeader::build(308, Some(2))?;
                response.insert_header("Location", location)?;
                response.insert_header("Content-Length", "0")?;
                return session
                    .write_response_header(Box::new(response), true)
                    .await;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::NotFound
                        | ErrorKind::PermissionDenied
                        | ErrorKind::NotADirectory
                        | ErrorKind::InvalidInput
                        | ErrorKind::IsADirectory
                ) =>
            {
                return empty(session, 404).await;
            }
            Err(e) => return Err(Error::because(InternalError, "cannot open static file", e)),
        };

        // A hit still requires successful path resolution and a readable file.
        let mut exchange = Exchange::default();
        if exchange
            .file(
                session,
                content,
                https,
                asset.modified,
                asset.len,
                asset.index,
            )
            .await?
        {
            return Ok(());
        }
        let mut response = ResponseHeader::build(200, Some(3))?;
        response.insert_header("Content-Type", asset.mime)?;
        response.insert_header("Content-Length", asset.len.to_string())?;
        response.insert_header("X-Content-Type-Options", "nosniff")?;
        exchange.header(&mut response)?;
        crate::http3::advertise(content, session, &mut response)?;
        session
            .write_response_header(Box::new(response), head || asset.len == 0)
            .await?;
        if !head && asset.len != 0 {
            asset.stream(session, &mut exchange).await?;
        }
        Ok(())
    }

    fn lookup(&self, path: PathBuf, trailing_slash: bool) -> io::Result<Lookup> {
        if path.as_os_str().is_empty() {
            return self.index(&path, trailing_slash);
        }
        let metadata = match self.root.metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if self.spa && e.kind() == ErrorKind::NotFound && path.extension().is_none() => {
                return self.file(Path::new(INDEX)).map(Lookup::File);
            }
            Err(e) => return Err(e),
        };
        if metadata.is_dir() {
            return self.index(&path, trailing_slash);
        }
        if trailing_slash || !metadata.is_file() {
            return Err(ErrorKind::NotFound.into());
        }
        self.file(&path).map(Lookup::File)
    }

    fn index(&self, directory: &Path, trailing_slash: bool) -> io::Result<Lookup> {
        for name in self.indexes.iter() {
            match self.file(&directory.join(name)) {
                Ok(asset) if trailing_slash => return Ok(Lookup::File(asset)),
                Ok(_) => return Ok(Lookup::AddSlash),
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        }
        Err(ErrorKind::NotFound.into())
    }

    fn file(&self, path: &Path) -> io::Result<Asset> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            // Do not block a filesystem thread opening a FIFO in place of a file.
            options.custom_flags(nix::libc::O_NONBLOCK);
        }
        let file = self.root.open_with(path, &options)?.into_std();
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(ErrorKind::NotFound.into());
        }
        let mime = mime_guess::from_path(path)
            .first_raw()
            .unwrap_or("application/octet-stream");
        Ok(Asset {
            file,
            len: metadata.len(),
            mime,
            modified: metadata.modified().ok(),
            index: path
                .file_name()
                .and_then(|name| self.indexes.iter().position(|n| name == n.as_str())),
        })
    }
}

impl Asset {
    async fn stream(self, session: &mut Session, exchange: &mut Exchange) -> Result<()> {
        // Bound both buffering and the bytes sent if a file changes during transfer.
        let mut file = tokio::fs::File::from_std(self.file).take(self.len);
        while file.limit() != 0 {
            let mut chunk = BytesMut::with_capacity(file.limit().min(CHUNK) as usize);
            let n = file
                .read_buf(&mut chunk)
                .await
                .map_err(|e| Error::because(InternalError, "cannot read static file", e))?;
            if n == 0 {
                return Err(Error::explain(
                    InternalError,
                    "static file truncated during transfer",
                ));
            }
            let end = file.limit() == 0;
            let mut body = Some(chunk.freeze());
            exchange.body(&mut body, end)?;
            session.write_response_body(body, end).await?;
        }
        Ok(())
    }
}

async fn empty(session: &mut Session, status: u16) -> Result<()> {
    let mut response = ResponseHeader::build(status, Some(2))?;
    response.insert_header("Content-Length", "0")?;
    if status == 405 {
        response.insert_header("Allow", "GET, HEAD")?;
    }
    session
        .write_response_header(Box::new(response), true)
        .await
}

fn relative_path(path: &str, prefix: &str) -> Option<PathBuf> {
    if path.starts_with("//") || path.contains('\\') {
        return None;
    }
    let suffix = path.strip_prefix(prefix)?;
    let relative = if prefix.ends_with('/') || suffix.is_empty() {
        suffix
    } else {
        suffix.strip_prefix('/')?
    };
    let mut result = PathBuf::new();
    if relative.is_empty() {
        return Some(result);
    }
    // Decode each component exactly once. A decoded separator must never create
    // a new component, even when the same config is moved between OSes.
    for raw in relative.split_terminator('/') {
        if raw.is_empty()
            || raw.split('%').skip(1).any(|s| {
                !s.as_bytes()
                    .get(..2)
                    .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
            })
        {
            return None;
        }
        let name = percent_decode_str(raw).decode_utf8().ok()?;
        if name.starts_with('.')
            || name.ends_with(['.', ' '])
            || name.contains(['/', '\\', ':'])
            || name.contains(char::is_control)
        {
            return None;
        }
        result.push(name.as_ref());
    }
    Some(result)
}
