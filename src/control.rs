//! Local control transport. The config path identifies an instance even when
//! the file has been deleted or contains invalid syntax.
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

pub use platform::Server;
const RELOAD: u8 = 1;
const STOP: u8 = 2;
#[cfg(target_os = "linux")]
const UPGRADE: u8 = 3;

#[cfg(target_os = "linux")]
pub async fn connect_upgrade(path: &Path) -> Result<tokio::net::UnixStream, String> {
    timeout(IO_TIMEOUT, async {
        let mut stream = platform::connect(&instance(path)).await?;
        stream.write_u8(UPGRADE).await?;
        Ok::<_, io::Error>(stream)
    })
    .await
    .map_err(|_| "upgrade connection timed out")?
    .map_err(|e| format!("cannot connect to running instance: {e}"))
}
const IO_TIMEOUT: Duration = Duration::from_secs(2);

fn instance(path: &Path) -> String {
    let mut hash = DefaultHasher::new();
    #[cfg(windows)]
    path.as_os_str()
        .to_string_lossy()
        .to_lowercase()
        .hash(&mut hash);
    #[cfg(unix)]
    path.hash(&mut hash);
    format!("plainroute-{:016x}", hash.finish())
}

pub struct Request {
    pub stop: bool,
    #[cfg(target_os = "linux")]
    pub upgrade: bool,
    pub(crate) stream: platform::Connection,
}

impl Request {
    pub async fn read(mut stream: platform::Connection) -> Option<Self> {
        let command = timeout(IO_TIMEOUT, stream.read_u8()).await.ok()?.ok()?;
        #[cfg(target_os = "linux")]
        let valid = matches!(command, RELOAD | STOP | UPGRADE);
        #[cfg(not(target_os = "linux"))]
        let valid = matches!(command, RELOAD | STOP);
        valid.then_some(Self {
            #[cfg(target_os = "linux")]
            upgrade: command == UPGRADE,
            stop: command == STOP,
            stream,
        })
    }

    pub async fn respond(mut self, result: Result<(), String>) {
        // Wait for acknowledgement before dropping a Windows pipe with pending writes.
        let _ = timeout(IO_TIMEOUT, async {
            let error = result.err().unwrap_or_default();
            self.stream.write_u32(error.len() as u32).await?;
            self.stream.write_all(error.as_bytes()).await?;
            self.stream.read_u8().await
        })
        .await;
    }
}

pub async fn request(path: &Path, command: &str) -> Result<(), String> {
    let result = timeout(Duration::from_secs(30), async {
        let mut stream = platform::connect(&instance(path)).await?;
        stream
            .write_u8(if command == "stop" { STOP } else { RELOAD })
            .await?;
        let size = stream.read_u32().await? as usize;
        if size > 65536 {
            return Err(io::Error::other("invalid control reply"));
        }
        let mut bytes = vec![0; size];
        stream.read_exact(&mut bytes).await?;
        stream.write_u8(0).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })
    .await
    .map_err(|_| format!("{command} timed out"))?
    .map_err(|e| format!("cannot {command} instance for {}: {e}", path.display()))?;
    if !result.is_empty() {
        return Err(result);
    }
    Ok(())
}
pub async fn send(path: &Path, command: &str) -> Result<(), String> {
    request(path, command).await?;
    println!(
        "{}",
        if command == "stop" {
            "shutdown started"
        } else {
            "configuration reloaded"
        }
    );
    Ok(())
}

pub fn bind(path: &Path) -> Result<Server, String> {
    Server::bind(&instance(path))
        .map_err(|e| format!("cannot open control channel for {}: {e}", path.display()))
}

#[cfg(windows)]
mod platform {
    use std::io;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    pub type Connection = NamedPipeServer;
    pub struct Server {
        name: String,
        pipe: NamedPipeServer,
    }

    impl Server {
        pub fn bind(id: &str) -> io::Result<Self> {
            let name = format!(r"\\.\pipe\{id}");
            let pipe = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .create(&name)?;
            Ok(Self { name, pipe })
        }

        pub async fn accept(&mut self) -> io::Result<Connection> {
            self.pipe.connect().await?;
            let next = ServerOptions::new()
                .reject_remote_clients(true)
                .create(&self.name)?;
            Ok(std::mem::replace(&mut self.pipe, next))
        }
    }

    pub async fn connect(id: &str) -> io::Result<NamedPipeClient> {
        const ERROR_PIPE_BUSY: i32 = 231;
        let name = format!(r"\\.\pipe\{id}");
        loop {
            match ClientOptions::new().open(&name) {
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                result => return result,
            }
        }
    }
}

#[cfg(unix)]
mod platform {
    use nix::unistd::geteuid;
    use std::io;
    use std::path::PathBuf;
    use tokio::net::{UnixListener, UnixStream};

    pub type Connection = UnixStream;
    pub struct Server {
        listener: UnixListener,
        #[cfg(not(target_os = "linux"))]
        path: PathBuf,
    }

    // Linux abstract sockets have no filesystem entry to clean up on a crash.
    #[cfg(target_os = "linux")]
    fn address(id: &str) -> io::Result<PathBuf> {
        Ok(PathBuf::from(format!("\0{id}-{}", geteuid())))
    }

    #[cfg(not(target_os = "linux"))]
    fn address(id: &str) -> io::Result<PathBuf> {
        use std::fs;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let dir = std::env::temp_dir().join(format!("plainroute-{}", geteuid()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(io::Error::other("unsafe control directory"));
        }
        Ok(dir.join(id))
    }

    impl Server {
        pub fn bind(id: &str) -> io::Result<Self> {
            let path = address(id)?;
            let listener = UnixListener::bind(&path)?;
            Ok(Self {
                listener,
                #[cfg(not(target_os = "linux"))]
                path,
            })
        }

        #[cfg(target_os = "linux")]
        pub fn inherited(listener: UnixListener) -> Self {
            Self { listener }
        }
        #[cfg(target_os = "linux")]
        pub fn listener(&self) -> &UnixListener {
            &self.listener
        }
        pub async fn accept(&self) -> io::Result<Connection> {
            loop {
                let (stream, _) = self.listener.accept().await?;
                if stream.peer_cred()?.uid() == geteuid().as_raw() {
                    return Ok(stream);
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    pub async fn connect(id: &str) -> io::Result<Connection> {
        let stream = UnixStream::connect(address(id)?).await?;
        if stream.peer_cred()?.uid() != geteuid().as_raw() {
            return Err(io::Error::other("unexpected control socket owner"));
        }
        Ok(stream)
    }
}
