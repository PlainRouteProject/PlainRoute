//! Independent layer-four listeners. Preparing a generation binds missing sockets
//! without starting a single accept task. Only a successful commit publishes it.
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
enum Transport {
    Tcp,
    Udp,
}
type Key = (Transport, SocketAddr);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Settings {
    target: SocketAddr,
    idle: Duration,
    connect: Duration,
    limit: usize,
}

#[derive(Debug, Default)]
pub struct Streams(Vec<(Key, Settings)>);

fn overlaps(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() != 0
        && a.port() == b.port()
        && a.is_ipv4() == b.is_ipv4()
        && (a.ip().is_unspecified() || b.ip().is_unspecified() || a.ip() == b.ip())
}

impl Streams {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn parse<'a>(
        &mut self,
        kind: &str,
        bind: &str,
        start: usize,
        lines: &mut impl Iterator<Item = (usize, &'a str)>,
    ) -> Result<(), String> {
        let protocol = match kind {
            "tcp" => Transport::Tcp,
            "udp" => Transport::Udp,
            _ => return Err(format!("line {start}: expected tcp or udp")),
        };
        let addr = bind
            .parse::<SocketAddr>()
            .or_else(|_| {
                bind.parse::<u16>()
                    .map(|p| SocketAddr::from(([127, 0, 0, 1], p)))
            })
            .map_err(|_| format!("line {start}: expected IP:port or port"))?;
        if self
            .0
            .iter()
            .any(|((t, a), _)| *t == protocol && (*a == addr || overlaps(addr, *a)))
        {
            return Err(format!("line {start}: duplicate {kind} address {addr}"));
        }
        let mut target = None;
        let mut idle = None;
        let mut connect = None;
        let mut limit = None;
        for (number, line) in lines {
            let parts: Vec<_> = line.split_whitespace().collect();
            let duration = |value: &str| {
                crate::config::parse_duration(value, "stream timeout")
                    .map_err(|e| format!("line {number}: {e}"))
                    .and_then(|d| {
                        if d <= Duration::from_secs(86400) {
                            Ok(d)
                        } else {
                            Err(format!("line {number}: maximum stream timeout is 86400s"))
                        }
                    })
            };
            match parts.as_slice() {
                ["proxy", peer] if target.is_none() => {
                    let resolved = peer
                        .to_socket_addrs()
                        .ok()
                        .and_then(|mut it| it.next())
                        .filter(|a| {
                            a.port() > 0
                                && !a.ip().is_unspecified()
                                && !a.ip().is_multicast()
                                && a.ip() != IpAddr::V4(std::net::Ipv4Addr::BROADCAST)
                        })
                        .ok_or_else(|| format!("line {number}: expected a resolvable host:port"))?;
                    target = Some(resolved);
                }
                ["timeout", "idle", value] if idle.is_none() => idle = Some(duration(value)?),
                ["timeout", "connect", value]
                    if protocol == Transport::Tcp && connect.is_none() =>
                {
                    connect = Some(duration(value)?)
                }
                ["limit", "connections", value] if limit.is_none() => {
                    // Each UDP peer needs a receive buffer and a bounded queue.
                    let max = if protocol == Transport::Tcp {
                        65536
                    } else {
                        512
                    };
                    limit = Some(
                        value
                            .parse::<usize>()
                            .ok()
                            .filter(|n| (1..=max).contains(n))
                            .ok_or_else(|| {
                                format!("line {number}: expected limit connections 1..{max}")
                            })?,
                    );
                }
                ["}"] => {
                    let tcp = protocol == Transport::Tcp;
                    let settings = Settings {
                        target: target
                            .ok_or_else(|| format!("line {start}: {kind} needs proxy host:port"))?,
                        idle: idle.unwrap_or(Duration::from_secs(if tcp { 300 } else { 30 })),
                        connect: connect.unwrap_or(Duration::from_secs(5)),
                        limit: limit.unwrap_or(if tcp { 1024 } else { 128 }),
                    };
                    if settings.target == addr
                        || (settings.target.ip().is_loopback() && overlaps(addr, settings.target))
                    {
                        return Err(format!(
                            "line {start}: {kind} proxy points to its own listener"
                        ));
                    }
                    self.0.push(((protocol, addr), settings));
                    return Ok(());
                }
                _ => {
                    return Err(format!(
                        "line {number}: invalid or duplicate {kind} setting"
                    ));
                }
            }
        }
        Err(format!("line {start}: unclosed {kind} block"))
    }

    pub fn validate(&self, http: &[(SocketAddr, bool)], http3: bool) -> Result<(), String> {
        for ((protocol, addr), _) in &self.0 {
            if http.iter().any(|(a, tls)| {
                overlaps(*addr, *a) && (*protocol == Transport::Tcp || (http3 && *tls))
            }) {
                return Err(format!("stream listener {addr} conflicts with HTTP"));
            }
        }
        Ok(())
    }
}

enum Bound {
    Tcp(TcpListener),
    Udp(Arc<UdpSocket>),
}

impl Bound {
    fn open((protocol, addr): Key) -> io::Result<Self> {
        let (kind, proto) = match protocol {
            Transport::Tcp => (Type::STREAM, Protocol::TCP),
            Transport::Udp => (Type::DGRAM, Protocol::UDP),
        };
        let socket = Socket::new(Domain::for_address(addr), kind, Some(proto))?;
        if addr.is_ipv6() {
            socket.set_only_v6(true)?
        }
        #[cfg(unix)]
        if protocol == Transport::Tcp {
            socket.set_reuse_address(true)?
        }
        socket.set_nonblocking(true)?;
        socket.bind(&addr.into())?;
        match protocol {
            Transport::Tcp => {
                socket.listen(1024)?;
                Ok(Self::Tcp(TcpListener::from_std(socket.into())?))
            }
            Transport::Udp => Ok(Self::Udp(Arc::new(UdpSocket::from_std(socket.into())?))),
        }
    }

    fn local(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Tcp(s) => s.local_addr(),
            Self::Udp(s) => s.local_addr(),
        }
    }
}

struct Listener {
    settings: watch::Sender<Settings>,
    local: SocketAddr,
}

type Candidate = (Key, Settings, Option<(Bound, SocketAddr)>);
pub struct Prepared(Vec<Candidate>);

#[derive(Default)]
pub struct Server {
    active: HashMap<Key, Listener>,
    tasks: JoinSet<()>,
}

impl Server {
    pub fn prepare(&self, streams: &Streams) -> Result<Prepared, String> {
        let mut items = Vec::new();
        for &(key, settings) in &streams.0 {
            let socket = if self.active.contains_key(&key) {
                None
            } else {
                let s = Bound::open(key)
                    .map_err(|e| format!("cannot bind {:?} listener {}: {e}", key.0, key.1))?;
                let local = s
                    .local()
                    .map_err(|e| format!("cannot read stream listener address: {e}"))?;
                Some((s, local))
            };
            items.push((key, settings, socket));
        }
        Ok(Prepared(items))
    }

    pub fn apply(&mut self, prepared: Prepared) {
        let mut active = HashMap::new();
        for (key, settings, socket) in prepared.0 {
            let listener = if let Some((socket, local)) = socket {
                let (tx, rx) = watch::channel(settings);
                self.tasks.spawn(async move {
                    match socket {
                        Bound::Tcp(s) => accept_tcp(s, rx).await,
                        Bound::Udp(s) => accept_udp(s, rx).await,
                    }
                });
                Listener {
                    settings: tx,
                    local,
                }
            } else {
                let listener = self.active.remove(&key).expect("prepared listener");
                if *listener.settings.borrow() != settings {
                    listener.settings.send_replace(settings);
                }
                listener
            };
            active.insert(key, listener);
        }
        // Dropping removed senders wakes their accept loops for draining.
        self.active = active;
        while self.tasks.try_join_next().is_some() {}
    }

    pub fn startup(&self) -> String {
        self.active
            .iter()
            .map(|((proto, _), entry)| {
                let name = if *proto == Transport::Tcp {
                    "tcp"
                } else {
                    "udp"
                };
                format!("plainroute {name} listening on {}\n", entry.local)
            })
            .collect()
    }

    pub async fn shutdown(&mut self, limit: Duration) {
        self.active.clear();
        let _ = timeout(limit, async {
            while self.tasks.join_next().await.is_some() {}
        })
        .await;
        self.tasks.shutdown().await;
    }
}

async fn accept_tcp(socket: TcpListener, mut config: watch::Receiver<Settings>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            changed=config.changed()=>if changed.is_err(){break},
            Some(_)=connections.join_next(),if !connections.is_empty()=>{},
            result=socket.accept()=>{
                let Ok((client,_))=result else{sleep(Duration::from_millis(100)).await;continue};
                let settings=*config.borrow();
                if connections.len()<settings.limit {
                    connections.spawn(tunnel(client,settings));
                }
            }
        }
    }
    drop(socket);
    while connections.join_next().await.is_some() {}
}

async fn tunnel(mut client: TcpStream, config: Settings) -> io::Result<()> {
    let mut backend = timeout(config.connect, TcpStream::connect(config.target)).await??;
    let (cr, cw) = client.split();
    let (br, bw) = backend.split();
    let activity = Notify::new();
    let transfer = async { tokio::try_join!(pump(cr, bw, &activity), pump(br, cw, &activity)) };
    tokio::pin!(transfer);
    loop {
        tokio::select! {
            result=&mut transfer=>return result.map(|_|()),
            _=activity.notified()=>{},
            _=sleep(config.idle)=>return Ok(()),
        }
    }
}

async fn pump(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    activity: &Notify,
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let n = input.read(&mut buffer).await?;
        if n == 0 {
            return output.shutdown().await;
        }
        output.write_all(&buffer[..n]).await?;
        activity.notify_one();
    }
}

async fn accept_udp(socket: Arc<UdpSocket>, mut config: watch::Receiver<Settings>) {
    let mut settings = *config.borrow_and_update();
    let mut peers = HashMap::<SocketAddr, mpsc::Sender<Vec<u8>>>::new();
    let mut sessions = JoinSet::new();
    let mut buffer = vec![0; 65536];
    loop {
        tokio::select! {
            biased;
            changed=config.changed()=>{
                if changed.is_err(){break}
                settings = *config.borrow_and_update();
                // In-flight replies from the previous target cannot be attributed
                // to a new UDP exchange. Close the old associations on change.
                sessions.shutdown().await;
                peers.clear();
            }
            Some(result)=sessions.join_next(),if !sessions.is_empty()=>{
                if let Ok(peer)=result { peers.remove(&peer); }
            }
            result=socket.recv_from(&mut buffer)=>{
                let Ok((size,peer))=result else{sleep(Duration::from_millis(10)).await;continue};
                if !peers.contains_key(&peer) && peers.len()>=settings.limit {continue}
                let sender=peers.entry(peer).or_insert_with(||{
                    let (tx,rx)=mpsc::channel(2);
                    let socket=socket.clone();
                    sessions.spawn(async move{
                        let _=relay_udp(socket,peer,settings,rx).await;
                        peer
                    });
                    tx
                });
                if let Ok(slot)=sender.try_reserve(){slot.send(buffer[..size].to_vec());}
            }
        }
    }
    sessions.shutdown().await;
}

async fn relay_udp(
    front: Arc<UdpSocket>,
    peer: SocketAddr,
    settings: Settings,
    mut packets: mpsc::Receiver<Vec<u8>>,
) -> io::Result<()> {
    let local = if settings.target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let upstream = UdpSocket::bind(local).await?;
    upstream.connect(settings.target).await?;
    let mut buffer = vec![0; 65536];
    loop {
        timeout(settings.idle, async {
            tokio::select! {
                Some(packet)=packets.recv()=>upstream.send(&packet).await,
                result=upstream.recv(&mut buffer)=>front.send_to(&buffer[..result?],peer).await,
            }
        })
        .await??;
    }
}
