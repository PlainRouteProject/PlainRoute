//! Linux live upgrades, over the same-UID control connection. Each tagged byte
//! carries exactly one listener. The old process retains its own descriptors
//! and serves until the new process confirms that startup succeeded.
use std::collections::HashSet;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::net::SocketAddr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::Duration;

use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketType, ipproto, recvmsg, sendmsg,
    sockopt,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::time::timeout;

use super::BoundListener;
use crate::config::Config;

const VERSION: [u8; 4] = *b"PRU\x01";
const CONTROL: u8 = b'C';
const ADMIN: u8 = b'A';
const HTTP: u8 = b'H';
const HTTPS: u8 = b'S';
const READY: u8 = b'R';
const ACK: u8 = b'K';

type Inherited = (
    UnixListener,
    Option<TcpListener>,
    Vec<TcpListener>,
    UnixStream,
);

async fn timed<T>(seconds: u64, op: impl Future<Output = io::Result<T>>) -> Result<T, String> {
    timeout(Duration::from_secs(seconds), op)
        .await
        .map_err(|_| "upgrade handshake timed out".to_string())?
        .map_err(|err| format!("upgrade handshake failed: {err}"))
}

async fn send(stream: &UnixStream, tag: u8, socket: BorrowedFd<'_>) -> io::Result<()> {
    stream
        .async_io(Interest::WRITABLE, || {
            let sockets = [socket];
            let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut storage);
            if !control.push(SendAncillaryMessage::ScmRights(&sockets)) {
                return Err(io::Error::other("insufficient ancillary space"));
            }
            let count = sendmsg(
                stream,
                &[IoSlice::new(&[tag])],
                &mut control,
                SendFlags::NOSIGNAL,
            )?;
            if count != 1 {
                return Err(io::Error::other("listener transfer failed"));
            }
            Ok(())
        })
        .await
}

async fn take(stream: &UnixStream, tag: u8) -> io::Result<OwnedFd> {
    stream
        .async_io(Interest::READABLE, || {
            let mut byte = [0];
            let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = RecvAncillaryBuffer::new(&mut storage);
            let message = recvmsg(
                stream,
                &mut [IoSliceMut::new(&mut byte)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )?;
            if message.bytes != 1
                || byte[0] != tag
                || message
                    .flags
                    .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
            {
                return Err(io::Error::other("missing or unexpected listener"));
            }
            let mut received = None;
            for item in control.drain() {
                let RecvAncillaryMessage::ScmRights(mut fds) = item else {
                    return Err(io::Error::other("unexpected ancillary data"));
                };
                if received.is_some() {
                    return Err(io::Error::other("extra ancillary data"));
                }
                received = fds.next();
                if fds.next().is_some() {
                    return Err(io::Error::other("extra listener"));
                }
            }
            let fd = received.ok_or_else(|| io::Error::other("missing listener descriptor"))?;
            if sockopt::socket_type(&fd)? != SocketType::STREAM || !sockopt::socket_acceptconn(&fd)?
            {
                return Err(io::Error::other(
                    "descriptor is not a listening stream socket",
                ));
            }
            Ok(fd)
        })
        .await
}

async fn tcp(
    stream: &UnixStream,
    tag: u8,
    mut expected: SocketAddr,
    seen: &mut HashSet<SocketAddr>,
) -> io::Result<TcpListener> {
    let fd = take(stream, tag).await?;
    if sockopt::socket_protocol(&fd)? != Some(ipproto::TCP) {
        return Err(io::Error::other("expected TCP listener"));
    }
    let socket = std::net::TcpListener::from(fd);
    let addr = socket.local_addr()?;
    if expected.port() == 0 {
        expected.set_port(addr.port());
    }
    if addr.port() == 0 || addr != expected || !seen.insert(addr) {
        return Err(io::Error::other(format!(
            "unexpected or duplicate listener {addr}"
        )));
    }
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket)
}

pub(super) async fn offer(
    mut stream: UnixStream,
    fingerprint: [u8; 32],
    control: &UnixListener,
    admin: Option<&TcpListener>,
    listeners: &[BoundListener],
) -> Result<(), String> {
    timed(15, async {
        let mut version = [0; 4];
        let mut requested = [0; 32];
        stream.read_exact(&mut version).await?;
        stream.read_exact(&mut requested).await?;
        if version != VERSION || fingerprint != requested {
            stream.write_u32(0).await?;
            return Err(io::Error::other(
                "upgrade protocol or active configuration mismatch",
            ));
        }
        let count = u32::try_from(listeners.len() + 1 + usize::from(admin.is_some()))
            .map_err(|_| io::Error::other("too many listeners"))?;
        stream.write_u32(count).await?;
        send(&stream, CONTROL, control.as_fd()).await?;
        if let Some(listener) = admin {
            send(&stream, ADMIN, listener.as_fd()).await?;
        }
        for listener in listeners {
            let tag = if listener.tls.is_some() { HTTPS } else { HTTP };
            send(&stream, tag, listener.socket.as_ref().as_fd()).await?;
        }
        if stream.read_u8().await? != READY {
            return Err(io::Error::other("replacement is not ready"));
        }
        stream.write_u8(ACK).await
    })
    .await
}

pub(super) async fn receive(
    mut stream: UnixStream,
    fingerprint: [u8; 32],
    config: &Config,
) -> Result<Inherited, String> {
    timed(10, async {
        stream.write_all(&VERSION).await?;
        stream.write_all(&fingerprint).await?;
        let count = stream.read_u32().await? as usize;
        if count == 0 {
            return Err(io::Error::other(
                "upgrade protocol or active configuration mismatch",
            ));
        }
        let addresses = &config.listeners.addresses;
        let admin_addr = config.admin.as_ref().map(|settings| settings.addr);
        if count != addresses.len() + 1 + usize::from(admin_addr.is_some()) {
            return Err(io::Error::other("listener count mismatch"));
        }
        let fd = take(&stream, CONTROL).await?;
        if sockopt::socket_domain(&fd)? != AddressFamily::UNIX {
            return Err(io::Error::other("expected Unix control listener"));
        }
        let control = std::os::unix::net::UnixListener::from(fd);
        control.set_nonblocking(true)?;
        let control = UnixListener::from_std(control)?;
        let address = control.local_addr()?;
        if address.as_abstract_name().is_none()
            || address.as_abstract_name() != stream.peer_addr()?.as_abstract_name()
        {
            return Err(io::Error::other("control listener address mismatch"));
        }
        let mut seen = HashSet::new();
        let admin = match admin_addr {
            Some(addr) => Some(tcp(&stream, ADMIN, addr, &mut seen).await?),
            None => None,
        };
        let mut listeners = Vec::with_capacity(addresses.len());
        for &(addr, secure) in addresses {
            let tag = if secure { HTTPS } else { HTTP };
            listeners.push(tcp(&stream, tag, addr, &mut seen).await?);
        }
        Ok((control, admin, listeners, stream))
    })
    .await
}

pub(super) async fn ready(mut stream: UnixStream) -> Result<(), String> {
    timed(5, async {
        stream.write_u8(READY).await?;
        if stream.read_u8().await? != ACK {
            return Err(io::Error::other(
                "previous process did not acknowledge readiness",
            ));
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reject_wrong_type_tag_port_or_duplicate() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut addr = listener.local_addr().unwrap();
        let mut seen = HashSet::new();
        send(&sender, HTTP, sender.as_fd()).await.unwrap();
        assert!(take(&receiver, HTTP).await.is_err());
        send(&sender, HTTP, listener.as_fd()).await.unwrap();
        assert!(take(&receiver, ADMIN).await.is_err());
        let port = addr.port();
        addr.set_port(if port == 1 { 2 } else { 1 });
        send(&sender, HTTP, listener.as_fd()).await.unwrap();
        assert!(tcp(&receiver, HTTP, addr, &mut seen).await.is_err());
        addr.set_port(0);
        send(&sender, HTTP, listener.as_fd()).await.unwrap();
        let inherited = tcp(&receiver, HTTP, addr, &mut seen).await.unwrap();
        assert_eq!(inherited.local_addr().unwrap().port(), port);
        send(&sender, HTTP, listener.as_fd()).await.unwrap();
        assert!(tcp(&receiver, HTTP, addr, &mut seen).await.is_err());
    }

    #[tokio::test]
    async fn abandoned_handoff_does_not_report_success() {
        let dir = tempfile::tempdir().unwrap();
        let control = UnixListener::bind(dir.path().join("control")).unwrap();
        let (server, mut client) = UnixStream::pair().unwrap();
        let abandon = async {
            client.write_all(&VERSION).await.unwrap();
            client.write_all(&[1; 32]).await.unwrap();
            assert_eq!(client.read_u32().await.unwrap(), 1);
            let _transferred = take(&client, CONTROL).await.unwrap();
            drop(client);
        };
        let (result, ()) = tokio::join!(offer(server, [1; 32], &control, None, &[]), abandon);
        assert!(result.is_err());
        assert!(control.local_addr().is_ok());
    }
}
