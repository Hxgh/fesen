mod membership;
#[cfg(test)]
mod tests;

pub(crate) use membership::crypto_provider;
pub use membership::{Allowed, Membership};

use crate::{
    local::{Identity, Log},
    platform::{self, Platform},
    stun,
};
use fesen_proto::{
    ALPN, CERT_NAME, Code, MAX_CANDIDATES, MAX_IPV6_CANDIDATES, Open, Peer, candidate, candidate6,
    stun_endpoint,
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use quinn::{
    AsyncUdpSocket, Connection, Endpoint, RecvStream, Runtime, SendStream, UdpPoller,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    udp::{RecvMeta, Transmit},
};
use rustls::{RootCertStore, pki_types::CertificateDer};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, IoSliceMut},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket},
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Semaphore, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

struct PeerConnection {
    conn: Connection,
    generation: u64,
    active_streams: Arc<AtomicUsize>,
    idle_since: Arc<Mutex<Instant>>,
}

pub(crate) struct StreamActivityGuard {
    active_streams: Arc<AtomicUsize>,
    idle_since: Arc<Mutex<Instant>>,
}

impl Drop for StreamActivityGuard {
    fn drop(&mut self) {
        if self.active_streams.fetch_sub(1, Ordering::AcqRel) == 1 {
            *self.idle_since.lock().unwrap() = Instant::now();
        }
    }
}

type ConnectionSlot = Arc<tokio::sync::Mutex<Option<PeerConnection>>>;

fn tune_quic_udp(raw: &UdpSocket) {
    let sock = socket2::SockRef::from(raw);
    #[cfg(target_os = "android")]
    const TARGETS: &[usize] = &[2 * 1024 * 1024, 1024 * 1024, 512 * 1024];
    #[cfg(not(target_os = "android"))]
    const TARGETS: &[usize] = &[4 * 1024 * 1024, 2 * 1024 * 1024, 1024 * 1024, 512 * 1024];

    let cur_rcv = sock.recv_buffer_size().unwrap_or(0);
    for &size in TARGETS {
        if cur_rcv >= size || sock.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    let cur_snd = sock.send_buffer_size().unwrap_or(0);
    for &size in TARGETS {
        if cur_snd >= size || sock.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
}

fn is_transient_send_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::TimedOut
            | io::ErrorKind::Interrupted
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::AddrNotAvailable
    ) {
        return true;
    }
    #[cfg(unix)]
    if let Some(raw) = err.raw_os_error() {
        return matches!(
            raw,
            libc::ENETDOWN
                | libc::ENETUNREACH
                | libc::EHOSTDOWN
                | libc::EHOSTUNREACH
                | libc::EADDRNOTAVAIL
                | libc::ENOBUFS
                | libc::ECONNRESET
                | libc::ECONNREFUSED
        );
    }
    #[cfg(windows)]
    if let Some(raw) = err.raw_os_error() {
        return matches!(
            raw,
            10049 | 10050 | 10051 | 10052 | 10054 | 10055 | 10061 | 10064 | 10065
        );
    }
    false
}

const PUNCH_MAGIC: &[u8] = b"fesen-hole/1";
const PUNCH_TTL: Duration = Duration::from_secs(15);
const PUNCH_DELAYS_MS: &[u64] = &[80, 100, 140, 200, 280, 380, 520];

pub(crate) fn punch_window() -> Duration {
    Duration::from_millis(PUNCH_DELAYS_MS.iter().sum())
}

#[derive(Debug)]
struct PunchInbox {
    recent: Mutex<VecDeque<(SocketAddr, Instant)>>,
    changed: watch::Sender<u64>,
    log: OnceLock<Arc<Log>>,
}

impl PunchInbox {
    fn new() -> Self {
        Self {
            recent: Mutex::new(VecDeque::new()),
            changed: watch::channel(0u64).0,
            log: OnceLock::new(),
        }
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn record(&self, addr: SocketAddr) {
        let valid = match addr {
            SocketAddr::V4(v4) => candidate(v4) || v4.ip().is_loopback() && v4.port() != 0,
            SocketAddr::V6(v6) => candidate6(v6),
        };
        if !valid {
            return;
        }
        let now = Instant::now();
        let first = {
            let mut list = self.recent.lock().unwrap();
            while list
                .front()
                .is_some_and(|(_, ts)| now.duration_since(*ts) > PUNCH_TTL)
            {
                list.pop_front();
            }
            let first = list
                .iter()
                .position(|(existing, _)| *existing == addr)
                .and_then(|index| list.remove(index))
                .is_none_or(|(_, ts)| now.duration_since(ts) > punch_window());
            if list.len() >= 16 {
                list.pop_front();
            }
            list.push_back((addr, now));
            first
        };
        if first && let Some(log) = self.log.get() {
            log.record_info("direct", || format!("punch rx from={addr}"));
        }
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn snapshot(&self) -> Vec<SocketAddr> {
        let now = Instant::now();
        let mut list = self.recent.lock().unwrap();
        list.retain(|(_, ts)| now.duration_since(*ts) <= PUNCH_TTL);
        list.iter().rev().map(|(addr, _)| *addr).collect()
    }
}

#[derive(Debug)]
struct ResilientSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    punches: Arc<PunchInbox>,
}

impl AsyncUdpSocket for ResilientSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        match self.inner.try_send(transmit) {
            Err(e) if is_transient_send_error(&e) => Ok(()),
            other => other,
        }
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let result = self.inner.poll_recv(cx, bufs, meta);
        if let Poll::Ready(Ok(n)) = result {
            for (buf, item) in bufs.iter().zip(&mut meta[..n]) {
                if item.stride > 0
                    && let Some(data) = buf.get(..item.len)
                    && data.len() <= item.stride
                    && data == PUNCH_MAGIC
                {
                    self.punches.record(item.addr);
                    item.len = 0;
                }
            }
        }
        result
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }
}

struct Path {
    endpoint: Endpoint,
    raw: UdpSocket,
    address: SocketAddr,
    stun: Option<Arc<stun::Socket>>,
    alive: AtomicBool,
}

impl Path {
    fn new(
        raw: UdpSocket,
        config: quinn::ServerConfig,
        observe: bool,
        punches: Arc<PunchInbox>,
    ) -> io::Result<Self> {
        tune_quic_udp(&raw);
        let address = raw.local_addr()?;
        let runtime = Arc::new(quinn::TokioRuntime);
        let socket: Arc<dyn AsyncUdpSocket> = Arc::new(ResilientSocket {
            inner: runtime.wrap_udp_socket(raw.try_clone()?)?,
            punches,
        });
        let stun = observe.then(|| stun::Socket::new(socket.clone()));
        let endpoint = Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(config),
            stun.as_ref().map_or(socket, |s| s.clone()),
            runtime,
        )?;
        Ok(Self {
            endpoint,
            raw,
            address,
            stun,
            alive: AtomicBool::new(true),
        })
    }

    fn port(&self) -> u16 {
        self.address.port()
    }

    fn matches(&self, address: SocketAddr) -> bool {
        self.address.is_ipv4() == address.is_ipv4()
    }

    async fn observe(&self, servers: &[SocketAddrV4]) -> Option<SocketAddrV4> {
        let socket = self.stun.as_ref()?;
        for &server in servers {
            if !self.alive.load(Ordering::Acquire) {
                break;
            }
            if let Some(address) = socket.observe(&self.raw, server).await {
                return self.alive.load(Ordering::Acquire).then_some(address);
            }
        }
        None
    }
}

struct Alternate {
    path: Arc<Path>,
    identity: (String, Vec<Ipv4Addr>),
}

// Preserve which socket replied, even when both map to the same address.
pub(crate) struct StunObservation {
    pub primary: Option<SocketAddrV4>,
    pub alternate: Option<SocketAddrV4>,
    pub issue: Option<String>,
}

impl StunObservation {
    #[cfg(test)]
    fn empty(reason: impl Into<String>) -> Self {
        Self {
            primary: None,
            alternate: None,
            issue: Some(reason.into()),
        }
    }
}

pub struct Direct {
    primary: Arc<Path>,
    alternate: watch::Sender<Option<Arc<Alternate>>>,
    server_config: quinn::ServerConfig,
    ipv6: Option<(Arc<Path>, RwLock<Vec<SocketAddrV6>>)>,
    punches: Arc<PunchInbox>,
    identity: Identity,
    pub membership: Arc<Membership>,
    pub cancel: CancellationToken,
    pub slots: Semaphore,
    connections: Mutex<HashMap<String, ConnectionSlot>>,
}

fn transport() -> Arc<quinn::TransportConfig> {
    static CONFIG: OnceLock<Arc<quinn::TransportConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            #[cfg(target_os = "android")]
            const STREAM_WINDOW: u32 = 2 * 1024 * 1024;
            #[cfg(not(target_os = "android"))]
            const STREAM_WINDOW: u32 = 4 * 1024 * 1024;

            #[cfg(target_os = "android")]
            const CONN_WINDOW: u32 = 8 * 1024 * 1024;
            #[cfg(not(target_os = "android"))]
            const CONN_WINDOW: u32 = 16 * 1024 * 1024;

            let mut config = quinn::TransportConfig::default();
            config.max_concurrent_bidi_streams(128u32.into());
            config.max_concurrent_uni_streams(0u32.into());
            config.stream_receive_window(STREAM_WINDOW.into());
            config.receive_window(CONN_WINDOW.into());
            config.send_window(u64::from(CONN_WINDOW));
            config.initial_rtt(Duration::from_millis(100));
            config.datagram_receive_buffer_size(None);
            config.max_idle_timeout(Some(
                quinn::IdleTimeout::try_from(Duration::from_secs(60)).unwrap(),
            ));
            config.keep_alive_interval(Some(Duration::from_secs(25)));
            Arc::new(config)
        })
        .clone()
}

#[derive(Debug)]
pub(crate) struct UdpBindError(pub(crate) io::Error);

impl std::fmt::Display for UdpBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "direct udp init failed: {}", self.0.kind())
    }
}

impl std::error::Error for UdpBindError {}

impl Direct {
    pub fn new(
        identity: Identity,
        platform: &dyn Platform,
        cancel: CancellationToken,
        observe: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let membership = Arc::new(Membership::default());
        let mut tls = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(membership.clone())
            .with_single_cert(identity.chain(), identity.key())?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.send_tls13_tickets = 0;
        let mut config =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        config.transport = transport();
        let punches = Arc::new(PunchInbox::new());
        let primary = Path::new(
            platform::udp(platform, None).map_err(UdpBindError)?,
            config.clone(),
            observe,
            punches.clone(),
        )
        .map_err(UdpBindError)?;
        let ipv6 = platform.ipv6_udp().and_then(|(raw, addresses)| {
            let path = Path::new(raw, config.clone(), false, punches.clone()).ok()?;
            let bound = format_ipv6_candidates(addresses, path.port());
            if bound.is_empty() {
                return None;
            }
            Some((Arc::new(path), RwLock::new(bound)))
        });
        let direct = Arc::new(Self {
            primary: Arc::new(primary),
            alternate: watch::channel(None).0,
            server_config: config,
            ipv6,
            punches,
            identity,
            membership,
            cancel,
            slots: Semaphore::new(256),
            connections: Mutex::new(HashMap::new()),
        });
        direct.refresh_alternate(platform);
        Ok(direct)
    }

    #[cfg(test)]
    pub fn local_port(&self) -> u16 {
        self.primary.port()
    }

    pub fn candidates(&self, primary: Vec<Ipv4Addr>) -> Vec<SocketAddrV4> {
        let current = self.alternate.borrow();
        let alternate = current
            .iter()
            .filter(|alt| alt.path.alive.load(Ordering::Acquire))
            .flat_map(|alt| {
                alt.identity
                    .1
                    .iter()
                    .map(move |&ip| SocketAddrV4::new(ip, alt.path.port()))
            });
        let port = self.primary.port();
        primary
            .into_iter()
            .map(|ip| SocketAddrV4::new(ip, port))
            .chain(alternate)
            .filter(|&addr| candidate(addr))
            .take(MAX_CANDIDATES)
            .collect()
    }

    // A secondary network may change while the primary stays usable. Swap
    // only that endpoint and wake the accept loop to listen on its successor.
    pub fn refresh_alternate(&self, platform: &dyn Platform) -> bool {
        let identity = platform.alternate_identity();
        let current = self.alternate.borrow().clone();
        if current.as_ref().map(|alt| &alt.identity) == identity.as_ref()
            && current
                .as_ref()
                .is_none_or(|alt| alt.path.alive.load(Ordering::Acquire))
        {
            return false;
        }
        let next = identity.and_then(|identity| {
            let (raw, ips) = platform.alternate_udp()?;
            if ips != identity.1 || Some(&identity) != platform.alternate_identity().as_ref() {
                return None;
            }
            let path = Path::new(
                raw,
                self.server_config.clone(),
                self.primary.stun.is_some(),
                self.punches.clone(),
            )
            .ok()?;
            Some(Arc::new(Alternate {
                path: Arc::new(path),
                identity,
            }))
        });
        if current.is_none() && next.is_none() {
            return false;
        }
        if let Some(old) = self.alternate.send_replace(next) {
            old.path.alive.store(false, Ordering::Release);
            old.path
                .endpoint
                .close(0u32.into(), b"secondary network changed");
        }
        true
    }

    pub fn set_log(&self, log: Arc<Log>) {
        let _ = self.punches.log.set(log);
    }

    pub fn has_ipv6(&self) -> bool {
        self.ipv6.is_some()
    }

    pub fn candidates6(&self) -> Vec<SocketAddrV6> {
        self.ipv6
            .as_ref()
            .map_or_else(Vec::new, |(_, addresses)| addresses.read().unwrap().clone())
    }

    pub fn refresh_ipv6(&self, ips: Vec<Ipv6Addr>) -> Vec<SocketAddrV6> {
        let Some((path, addresses)) = &self.ipv6 else {
            return Vec::new();
        };
        let next = format_ipv6_candidates(ips, path.port());
        let mut guard = addresses.write().unwrap();
        *guard = next.clone();
        next
    }

    fn paths(&self) -> impl Iterator<Item = Arc<Path>> {
        std::iter::once(self.primary.clone())
            .chain(self.alternate.borrow().as_ref().map(|alt| alt.path.clone()))
            .chain(self.ipv6.iter().map(|(path, _)| path.clone()))
            .filter(|path| path.alive.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(crate) async fn discover(
        &self,
        platform: &dyn Platform,
        endpoint: &str,
        partial: impl FnOnce(StunObservation),
    ) -> StunObservation {
        match self.resolve_stun(platform, endpoint).await {
            Ok(servers) => self.discover_servers(&servers, true, partial).await,
            Err(issue) => StunObservation::empty(issue),
        }
    }

    pub(crate) async fn resolve_stun(
        &self,
        platform: &dyn Platform,
        endpoint: &str,
    ) -> Result<Vec<SocketAddrV4>, String> {
        let Some((host, port)) = stun_endpoint(endpoint) else {
            return Err("invalid_endpoint".to_owned());
        };
        let hosts = match timeout(
            Duration::from_secs(2),
            platform::resolve_ipv4(platform, host, port),
        )
        .await
        {
            Ok(Ok(hosts)) => hosts,
            Ok(Err(err)) => {
                if let Some(reason) = err
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<platform::DnsReason>())
                {
                    return Err(format!("dns_error({})", reason.0));
                }
                return Err(format!("dns_error({:?})", err.kind()));
            }
            Err(_) => return Err("dns_timeout".to_owned()),
        };
        let servers: Vec<SocketAddrV4> = hosts
            .into_iter()
            .filter(|a| {
                !a.ip().is_unspecified() && !a.ip().is_multicast() && !a.ip().is_broadcast()
            })
            .take(3)
            .collect();
        if servers.is_empty() {
            return Err("dns_empty".to_owned());
        }
        Ok(servers)
    }

    pub(crate) async fn discover_servers(
        &self,
        servers: &[SocketAddrV4],
        include_alternate: bool,
        partial: impl FnOnce(StunObservation),
    ) -> StunObservation {
        let secondary = include_alternate
            .then(|| self.alternate.borrow().clone())
            .flatten();
        // Publish a usable mapping without making it wait for a degraded
        // sibling. Each socket independently stops at its first valid reply.
        let primary = self.primary.observe(servers);
        let alternate = async { secondary.as_ref()?.path.observe(servers).await };
        tokio::pin!(primary, alternate);
        let (primary, alternate) = tokio::select! {
            first = &mut primary => {
                if first.is_some() && secondary.is_some() {
                    partial(StunObservation { primary: first, alternate: None, issue: None });
                }
                (first, alternate.await)
            }
            first = &mut alternate => {
                if first.is_some() {
                    partial(StunObservation { primary: None, alternate: first, issue: None });
                }
                (primary.await, first)
            }
        };
        let issue = match (primary, alternate) {
            (None, None) => Some(format!("no_reply count={}", servers.len())),
            (None, Some(_)) => Some("primary_no_reply".to_owned()),
            (Some(_), None) if secondary.is_some() => Some("alternate_no_reply".to_owned()),
            _ => None,
        };
        StunObservation {
            primary,
            alternate,
            issue,
        }
    }

    pub fn probe(&self, data: &[u8], to: SocketAddrV4) {
        let _ = self.primary.raw.send_to(data, to);
    }

    pub fn punch(self: &Arc<Self>, candidates: &[SocketAddr], cancel: CancellationToken) {
        if candidates.is_empty() {
            return;
        }
        let candidates = candidates.to_vec();
        let this = self.clone();
        tokio::spawn(async move {
            for step in 0..=PUNCH_DELAYS_MS.len() {
                if this.cancel.is_cancelled() || cancel.is_cancelled() {
                    break;
                }
                for path in this.paths() {
                    for &a in candidates.iter().filter(|&&a| path.matches(a)) {
                        let _ = path.raw.send_to(PUNCH_MAGIC, a);
                    }
                }
                if let Some(&delay) = PUNCH_DELAYS_MS.get(step) {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
            }
        });
    }

    pub fn has_punches(&self) -> bool {
        !self.punches.snapshot().is_empty()
    }

    pub fn close(&self) {
        self.cancel.cancel();
        self.membership.invalidate();
        for path in self.paths() {
            path.endpoint.close(0u32.into(), b"closed");
        }
        self.connections.lock().unwrap().clear();
    }

    pub fn renew(&self, peers: Vec<Peer>) -> Vec<String> {
        // A device can keep its certificate while replacing its underlay socket.
        // Never carry a cached QUIC path across that control-session boundary.
        let changed = self.membership.renew(peers);
        let mut connections = self.connections.lock().unwrap();
        for id in &changed {
            if let Some(slot) = connections.remove(id)
                && let Ok(mut guard) = slot.try_lock()
                && let Some(peer) = guard.take()
            {
                peer.conn.close(0u32.into(), b"session changed");
            }
        }
        connections.retain(|id, slot| {
            if self.membership.peer(id).is_some() {
                return true;
            }
            if let Ok(mut slot) = slot.try_lock()
                && let Some(peer) = slot.take()
            {
                peer.conn.close(0u32.into(), b"revoked");
            }
            false
        });
        changed
    }

    pub async fn accept(&self) -> Option<quinn::Incoming> {
        async fn optional(path: Option<&Arc<Path>>) -> Option<quinn::Incoming> {
            match path {
                Some(path) if path.alive.load(Ordering::Acquire) => {
                    let next = path.endpoint.accept().await;
                    if next.is_none() {
                        path.alive.store(false, Ordering::Release);
                    }
                    next
                }
                _ => std::future::pending().await,
            }
        }
        let mut alternate = self.alternate.subscribe();
        loop {
            let current = alternate.borrow_and_update().clone();
            tokio::select! {
                _ = self.cancel.cancelled() => return None,
                incoming = self.primary.endpoint.accept() => return incoming,
                _ = alternate.changed() => continue,
                incoming = optional(current.as_ref().map(|alt| &alt.path)) => {
                    if let Some(inc) = incoming {
                        return Some(inc);
                    }
                }
                incoming = optional(self.ipv6.as_ref().map(|(path, _)| path)) => {
                    if let Some(inc) = incoming {
                        return Some(inc);
                    }
                }
            }
        }
    }

    pub fn drop_connection(&self, peer: &str, dead: &Connection) {
        let slot = self.connections.lock().unwrap().get(peer).cloned();
        if let Some(slot) = slot
            && let Ok(mut guard) = slot.try_lock()
            && guard
                .as_ref()
                .is_some_and(|p| p.conn.stable_id() == dead.stable_id())
        {
            guard.take();
        }
    }

    pub fn evict_stale_peer(&self, peer: &str, active_remote: SocketAddr) {
        let slot = self.connections.lock().unwrap().get(peer).cloned();
        if let Some(slot) = slot
            && let Ok(mut guard) = slot.try_lock()
            && guard
                .as_ref()
                .is_some_and(|p| p.conn.remote_address() != active_remote)
        {
            guard.take();
        }
    }

    pub(crate) fn track_stream(&self, peer: &str, conn: &Connection) -> Option<StreamActivityGuard> {
        let slot = self.connections.lock().unwrap().get(peer).cloned()?;
        let guard = slot.try_lock().ok()?;
        let entry = guard.as_ref()?;
        if entry.conn.stable_id() != conn.stable_id() {
            return None;
        }
        entry.active_streams.fetch_add(1, Ordering::AcqRel);
        Some(StreamActivityGuard {
            active_streams: entry.active_streams.clone(),
            idle_since: entry.idle_since.clone(),
        })
    }

    /// Close cached QUIC connections that have zero active streams for `idle_for`,
    /// preventing idle keepalive UDP traffic from waking mobile cellular radios.
    pub fn prune_idle(&self, idle_for: Duration) -> Option<Instant> {
        let now = Instant::now();
        let mut next_wake: Option<Instant> = None;
        let mut connections = self.connections.lock().unwrap();
        connections.retain(|_, slot| {
            let Ok(mut guard) = slot.try_lock() else {
                // Handshake in flight: recheck once idle_for elapses.
                let soon = now + idle_for;
                next_wake = Some(next_wake.map_or(soon, |prev| prev.min(soon)));
                return true;
            };
            let Some(entry) = guard.as_ref() else {
                return false;
            };
            if entry.conn.close_reason().is_some() {
                guard.take();
                return false;
            }
            if entry.active_streams.load(Ordering::Acquire) > 0 {
                return true;
            }
            let idle_since = *entry.idle_since.lock().unwrap();
            let expire_at = idle_since + idle_for;
            if now >= expire_at {
                if let Some(stale) = guard.take() {
                    stale.conn.close(0u32.into(), b"idle");
                }
                return false;
            }
            next_wake = Some(next_wake.map_or(expire_at, |prev| prev.min(expire_at)));
            true
        });
        next_wake
    }

    pub fn identify(&self, conn: &Connection) -> Option<Allowed> {
        let chain = conn
            .peer_identity()?
            .downcast::<Vec<CertificateDer<'static>>>()
            .ok()?;
        self.membership.certificate(chain.first()?.as_ref())
    }

    pub async fn connect<F, Fut>(
        self: &Arc<Self>,
        peer: &str,
        mut candidates: F,
    ) -> Result<(Connection, Allowed), (&'static str, Code)>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<SocketAddr>, Code>>,
    {
        let slot = {
            let mut connections = self.connections.lock().unwrap();
            if let Some(slot) = connections.get(peer) {
                slot.clone()
            } else {
                let slot = ConnectionSlot::default();
                connections.insert(peer.to_owned(), slot.clone());
                slot
            }
        };
        let mut slot = slot.lock().await;
        let allowed = self.membership.peer(peer).ok_or(("directory", Code::Offline))?;
        if let Some(existing) = slot.as_ref()
            && existing.generation == allowed.generation
            && existing.conn.close_reason().is_none()
            && self.identify(&existing.conn).is_some()
        {
            *existing.idle_since.lock().unwrap() = Instant::now();
            return Ok((existing.conn.clone(), allowed));
        }
        slot.take();
        let conn = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(("control", Code::NotConnected)),
            _ = allowed.cancel.cancelled() => return Err(("directory", Code::Unauthorized)),
            result = async {
                // A fresh exchange also reopens NAT pinholes when the advertised
                // addresses did not change. Keep retries inside this peer's slot.
                for attempt in 1..=2 {
                    let addresses = candidates().await.inspect_err(|err| {
                        if let Some(log) = self.punches.log.get() {
                            log.record_info("direct", || format!("stage=candidates peer={peer:.8} attempt={attempt} err={err:?}"));
                        }
                    }).map_err(|error| ("candidates", error))?;
                    match self.connect_candidates(&allowed.certificate, &addresses).await {
                        Ok(conn) => return Ok(conn),
                        Err(Code::DirectFailed) => {
                            if let Some(log) = self.punches.log.get() {
                                log.record_info("direct", || format!("stage=handshake peer={peer:.8} generation={} attempt={attempt} candidates={}", allowed.generation, addresses.len()));
                            }
                        }
                        Err(err) => return Err(("handshake", err)),
                    }
                }
                Err(("handshake", Code::DirectFailed))
            } => result?,
        };
        *slot = Some(PeerConnection {
            conn: conn.clone(),
            generation: allowed.generation,
            active_streams: Arc::new(AtomicUsize::new(0)),
            idle_since: Arc::new(Mutex::new(Instant::now())),
        });
        Ok((conn, allowed))
    }

    async fn connect_candidates(
        &self,
        cert: &[u8],
        candidates: &[SocketAddr],
    ) -> Result<Connection, Code> {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(cert.to_vec()))
            .map_err(|_| Code::Unauthorized)?;
        let mut tls = rustls::ClientConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| Code::Internal)?
            .with_root_certificates(roots)
            .with_client_auth_cert(self.identity.chain(), self.identity.key())
            .map_err(|_| Code::Internal)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut config = quinn::ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(tls).map_err(|_| Code::Internal)?,
        ));
        config.transport_config(transport());
        let mut punch_rx = self.punches.subscribe();
        let mut racers = FuturesUnordered::new();
        let mut tried = HashSet::new();
        let paths: Vec<_> = self.paths().collect();
        let add_addr = |addr: SocketAddr,
                        racers: &mut FuturesUnordered<_>,
                        tried: &mut HashSet<SocketAddr>| {
            if !tried.insert(addr) {
                return;
            }
            for path in &paths {
                if path.matches(addr)
                    && let Ok(race) = path.endpoint.connect_with(config.clone(), addr, CERT_NAME)
                {
                    racers.push(race);
                }
            }
        };
        for &candidate in candidates {
            add_addr(candidate, &mut racers, &mut tried);
        }
        for punch_addr in self.punches.snapshot() {
            add_addr(punch_addr, &mut racers, &mut tried);
        }
        timeout(Duration::from_secs(4), async {
            loop {
                tokio::select! {
                    biased;
                    result = racers.next(), if !racers.is_empty() => {
                        let Some(result) = result else {
                            continue;
                        };
                        if let Ok(conn) = result {
                            let verified = conn
                                .peer_identity()
                                .and_then(|key| key.downcast::<Vec<CertificateDer<'static>>>().ok())
                                .is_some_and(|chain| {
                                    chain.first().is_some_and(|leaf| leaf.as_ref() == cert)
                                });
                            if verified {
                                return Ok(conn);
                            }
                            conn.close(0u32.into(), b"invalid identity");
                        }
                    }
                    Ok(()) = punch_rx.changed() => {
                        for punch_addr in self.punches.snapshot() {
                            add_addr(punch_addr, &mut racers, &mut tried);
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(800)), if racers.is_empty() => {
                        return Err(Code::DirectFailed);
                    }
                }
            }
        })
        .await
        .map_err(|_| Code::DirectFailed)?
    }
}

fn format_ipv6_candidates(addresses: Vec<Ipv6Addr>, port: u16) -> Vec<SocketAddrV6> {
    if port == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for ip in addresses {
        let addr = SocketAddrV6::new(ip, port, 0, 0);
        if candidate6(addr) && !out.contains(&addr) {
            out.push(addr);
            if out.len() == MAX_IPV6_CANDIDATES {
                break;
            }
        }
    }
    out
}

pub async fn frame_in<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    let count = stream.read_u32().await? as usize;
    if count == 0 || count > 4096 {
        return Err(io::Error::other("invalid frame"));
    }
    if count <= 256 {
        let mut stack = [0u8; 256];
        stream.read_exact(&mut stack[..count]).await?;
        serde_json::from_slice(&stack[..count]).map_err(io::Error::other)
    } else {
        let mut data = vec![0; count];
        stream.read_exact(&mut data).await?;
        serde_json::from_slice(&data).map_err(io::Error::other)
    }
}

pub async fn frame_out<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    body: &T,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&[0u8; 4]);
    serde_json::to_writer(&mut buf, body).map_err(io::Error::other)?;
    let len = buf.len() - 4;
    if len > 4096 {
        return Err(io::Error::other("invalid frame"));
    }
    buf[..4].copy_from_slice(&(len as u32).to_be_bytes());
    stream.write_all(&buf).await?;
    stream.flush().await
}

pub async fn open(conn: &Connection, req: &Open) -> Result<(SendStream, RecvStream), Code> {
    timeout(Duration::from_secs(9), async {
        let (mut tx, mut rx) = conn.open_bi().await.map_err(|_| Code::DirectFailed)?;
        frame_out(&mut tx, req)
            .await
            .map_err(|_| Code::DirectFailed)?;
        if let Some(error) = frame_in::<Option<Code>>(&mut rx)
            .await
            .map_err(|_| Code::DirectFailed)?
        {
            return Err(error);
        }
        Ok((tx, rx))
    })
    .await
    .map_err(|_| Code::DirectFailed)?
}
