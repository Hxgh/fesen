use crate::{node::Core, packets, routing::Destination};
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::Semaphore,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// Localhost authenticated SOCKS5 + `.fesen`-only DNS responder used when Android
/// runs Fesen in Eco-VPN delegated mode behind a trusted sibling VPN host.
pub(crate) struct EcoBridge {
    pub socks5_port: u16,
    pub dns_port: u16,
    pub username: String,
    pub password: String,
    cancel: CancellationToken,
}

impl EcoBridge {
    pub(crate) async fn start(core: Arc<Core>) -> io::Result<Self> {
        let username = hex::encode(rand::random::<[u8; 16]>());
        let password = hex::encode(rand::random::<[u8; 16]>());

        let socks_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let socks5_port = socks_listener.local_addr()?.port();

        let dns_udp = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
        let dns_port = dns_udp.local_addr()?.port();
        // Best-effort TCP listener on the same ephemeral port for truncated/TCP DNS queries.
        let dns_tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, dns_port)).await.ok();

        let cancel = core.quit.child_token();

        {
            let core = core.clone();
            let cancel = cancel.clone();
            let user = Arc::new(username.clone());
            let pass = Arc::new(password.clone());
            tokio::spawn(async move {
                serve_socks5(core, socks_listener, user, pass, cancel).await;
            });
        }

        {
            let core = core.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                serve_dns_udp(core, dns_udp, cancel).await;
            });
        }

        if let Some(listener) = dns_tcp {
            let core = core.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                serve_dns_tcp(core, listener, cancel).await;
            });
        }

        Ok(Self {
            socks5_port,
            dns_port,
            username,
            password,
            cancel,
        })
    }

    pub(crate) fn stop(&self) {
        self.cancel.cancel();
    }
}

impl Drop for EcoBridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn write_socks_reply(stream: &mut TcpStream, code: u8) -> io::Result<()> {
    stream
        .write_all(&[0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;
    stream.flush().await
}

async fn serve_socks5(
    core: Arc<Core>,
    listener: TcpListener,
    username: Arc<String>,
    password: Arc<String>,
    cancel: CancellationToken,
) {
    let slots = Arc::new(Semaphore::new(256));
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        let Ok((stream, _)) = accepted else {
            break;
        };
        let _ = stream.set_nodelay(true);
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let core = core.clone();
        let username = username.clone();
        let password = password.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let _ = handle_socks5_conn(core, stream, &username, &password, cancel).await;
        });
    }
}

async fn handle_socks5_conn(
    core: Arc<Core>,
    mut stream: TcpStream,
    username: &str,
    password: &str,
    cancel: CancellationToken,
) -> io::Result<()> {
    // 1. Greeting + RFC 1929 authentication (bounded timeout).
    let target = timeout(Duration::from_secs(5), async {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).await?;
        if head[0] != 0x05 || head[1] == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid socks5 greeting"));
        }
        let mut methods = vec![0u8; head[1] as usize];
        stream.read_exact(&mut methods).await?;
        if !methods.contains(&0x02) {
            let _ = stream.write_all(&[0x05, 0xff]).await;
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "auth required"));
        }
        stream.write_all(&[0x05, 0x02]).await?;

        let mut auth_head = [0u8; 2];
        stream.read_exact(&mut auth_head).await?;
        if auth_head[0] != 0x01 {
            let _ = stream.write_all(&[0x01, 0x01]).await;
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid auth version"));
        }
        let mut user = vec![0u8; auth_head[1] as usize];
        stream.read_exact(&mut user).await?;
        let plen = stream.read_u8().await? as usize;
        let mut pass = vec![0u8; plen];
        stream.read_exact(&mut pass).await?;
        if !ct_eq(&user, username.as_bytes()) || !ct_eq(&pass, password.as_bytes()) {
            let _ = stream.write_all(&[0x01, 0x01]).await;
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "auth failed"));
        }
        stream.write_all(&[0x01, 0x00]).await?;

        // 2. Request header: VER CMD RSV ATYP
        let mut req = [0u8; 4];
        stream.read_exact(&mut req).await?;
        if req[0] != 0x05 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid socks5 request"));
        }
        if req[1] != 0x01 {
            let _ = write_socks_reply(&mut stream, 0x07).await;
            return Err(io::Error::new(io::ErrorKind::Unsupported, "only CONNECT supported"));
        }
        let ip = match req[3] {
            0x01 => {
                let mut octets = [0u8; 4];
                stream.read_exact(&mut octets).await?;
                Ipv4Addr::from(octets)
            }
            0x03 => {
                let dlen = stream.read_u8().await? as usize;
                let mut raw = vec![0u8; dlen];
                stream.read_exact(&mut raw).await?;
                let host = std::str::from_utf8(&raw)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 host"))?
                    .trim_end_matches('.')
                    .to_ascii_lowercase();
                if let Ok(ip) = host.parse::<Ipv4Addr>() {
                    ip
                } else if let Some(ip) = core.routes.read().unwrap().aliases.get(&host).copied() {
                    ip
                } else {
                    let mut _port = [0u8; 2];
                    let _ = stream.read_exact(&mut _port).await;
                    let _ = write_socks_reply(&mut stream, 0x04).await;
                    return Err(io::Error::new(io::ErrorKind::NotFound, "unknown fesen host"));
                }
            }
            _ => {
                let _ = write_socks_reply(&mut stream, 0x08).await;
                return Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported atyp"));
            }
        };
        let port = stream.read_u16().await?;
        let target = SocketAddrV4::new(ip, port);
        if matches!(
            core.routes.read().unwrap().destination(target),
            Destination::Reject
        ) {
            let _ = write_socks_reply(&mut stream, 0x02).await;
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "route rejected"));
        }
        write_socks_reply(&mut stream, 0x00).await?;
        Ok::<_, io::Error>(target)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "socks5 handshake timeout"))??;

    tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        res = core.forward_from(stream, target, None) => {
            if let Err(code) = res
                && code != fesen_proto::Code::Unauthorized
            {
                core.report(code);
            }
            Ok(())
        }
    }
}

async fn serve_dns_udp(core: Arc<Core>, socket: Arc<UdpSocket>, cancel: CancellationToken) {
    let mut buf = vec![0u8; 4096];
    loop {
        let received = tokio::select! {
            _ = cancel.cancelled() => break,
            res = socket.recv_from(&mut buf) => res,
        };
        let Ok((n, from)) = received else {
            break;
        };
        if let Some(reply) = packets::answer_fesen_dns(&core, &buf[..n]) {
            let _ = socket.send_to(&reply, from).await;
        }
    }
}

async fn serve_dns_tcp(core: Arc<Core>, listener: TcpListener, cancel: CancellationToken) {
    let slots = Arc::new(Semaphore::new(32));
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        let Ok((mut stream, _)) = accepted else {
            break;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let core = core.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let _ = timeout(Duration::from_secs(5), async {
                let len = stream.read_u16().await? as usize;
                if !(12..=4096).contains(&len) {
                    return Ok::<_, io::Error>(());
                }
                let mut query = vec![0u8; len];
                stream.read_exact(&mut query).await?;
                if let Some(reply) = packets::answer_fesen_dns(&core, &query) {
                    stream.write_u16(reply.len() as u16).await?;
                    stream.write_all(&reply).await?;
                }
                stream.shutdown().await
            })
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Network, Platform, Tun};
    use std::net::Ipv4Addr;

    struct DummyPlatform;
    impl Platform for DummyPlatform {
        fn network(&self) -> io::Result<Network> {
            Ok(Network::default())
        }
        fn protect(&self, _: &socket2::Socket, _: Option<Ipv4Addr>) -> io::Result<()> {
            Ok(())
        }
        fn apply(&self, _: &Tun) -> io::Result<()> {
            Ok(())
        }
        fn write_packet(&self, _: &[u8]) {}
        fn set_input(&self, _: tokio::sync::mpsc::Sender<Vec<u8>>) {}
    }

    fn build_dns_query(id: u16, labels: &[&str], qtype: u16) -> Vec<u8> {
        let mut q = Vec::new();
        q.extend_from_slice(&id.to_be_bytes());
        q.extend_from_slice(&[0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
        for label in labels {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&1u16.to_be_bytes());
        q
    }

    #[tokio::test]
    async fn eco_bridge_enforces_socks5_auth_and_answers_only_fesen_dns() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().to_path_buf(), Arc::new(DummyPlatform), false).unwrap();
        // Wait for route_worker's initial empty pass to settle before seeding a test alias.
        timeout(Duration::from_secs(2), async {
            while !core.routes.read().unwrap().installed {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        core.routes
            .write()
            .unwrap()
            .aliases
            .insert("nas.fesen".into(), Ipv4Addr::new(198, 18, 0, 9));

        let bridge = EcoBridge::start(core.clone()).await.unwrap();

        // 1. DNS UDP: known `.fesen` A record -> NOERROR + 198.18.0.9.
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        udp.connect((Ipv4Addr::LOCALHOST, bridge.dns_port))
            .await
            .unwrap();
        let query_a = build_dns_query(0x1122, &["nas", "fesen"], 1);
        udp.send(&query_a).await.unwrap();
        let mut buf = [0u8; 512];
        let n = timeout(Duration::from_secs(2), udp.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..2], &[0x11, 0x22]);
        assert_eq!(buf[3] & 0x0f, 0); // NOERROR
        assert_eq!(buf[7], 1); // 1 answer
        assert_eq!(&buf[n - 4..n], &[198, 18, 0, 9]);

        // 2. DNS UDP: known `.fesen` AAAA -> NOERROR + 0 answers (NODATA).
        let query_aaaa = build_dns_query(0x2233, &["nas", "fesen"], 28);
        udp.send(&query_aaaa).await.unwrap();
        let _ = timeout(Duration::from_secs(2), udp.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(buf[3] & 0x0f, 0);
        assert_eq!(buf[7], 0);

        // 3. DNS UDP: unknown `.fesen` -> NXDOMAIN (3).
        let query_missing = build_dns_query(0x3344, &["missing", "fesen"], 1);
        udp.send(&query_missing).await.unwrap();
        let _ = timeout(Duration::from_secs(2), udp.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(buf[3] & 0x0f, 3);

        // 4. DNS UDP: non-`.fesen` -> REFUSED (5).
        let query_other = build_dns_query(0x4455, &["example", "com"], 1);
        udp.send(&query_other).await.unwrap();
        let _ = timeout(Duration::from_secs(2), udp.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(buf[3] & 0x0f, 5);

        // 5. SOCKS5: reject NO_AUTH (0x00) only greeting.
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.socks5_port))
            .await
            .unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut resp = [0u8; 2];
        s.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, [0x05, 0xff]);

        // 6. SOCKS5: reject wrong password.
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.socks5_port))
            .await
            .unwrap();
        s.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        s.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, [0x05, 0x02]);
        let mut auth = vec![0x01, bridge.username.len() as u8];
        auth.extend_from_slice(bridge.username.as_bytes());
        auth.push(5);
        auth.extend_from_slice(b"wrong");
        s.write_all(&auth).await.unwrap();
        s.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, [0x01, 0x01]);

        // 7. SOCKS5: accept valid credentials and reject unrouted IPv4 with 0x02.
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.socks5_port))
            .await
            .unwrap();
        s.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        s.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, [0x05, 0x02]);
        let mut auth = vec![0x01, bridge.username.len() as u8];
        auth.extend_from_slice(bridge.username.as_bytes());
        auth.push(bridge.password.len() as u8);
        auth.extend_from_slice(bridge.password.as_bytes());
        s.write_all(&auth).await.unwrap();
        s.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, [0x01, 0x00]);
        s.write_all(&[0x05, 0x01, 0x00, 0x01, 198, 18, 0, 99, 0x00, 0x50])
            .await
            .unwrap();
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep[1], 0x02);

        bridge.stop();
        core.stop();
        core.wait_stopped().await;
    }
}
