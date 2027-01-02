use crate::{
    direct::{self, Allowed, Direct},
    local::{Identity, Log},
    node::Core,
    platform::{self, Platform},
};
use futures_util::{SinkExt, StreamExt};
use fesen_proto::{
    Call, Code, Credential, Event, HEARTBEAT, Hello, LEASE, MAX_CANDIDATES, MAX_DEVICES, MAX_FRAME,
    MAX_HEARTBEAT_SECS, MAX_IPV6_CANDIDATES, PROBE_PREFIX, PROTOCOL, Request, candidate,
    candidate6, stun_endpoint,
};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::{
    net::TcpStream,
    sync::{OnceCell, broadcast, mpsc, oneshot},
    time::{Instant, interval, timeout},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;
use url::Url;

pub(crate) async fn tls_client_config() -> Result<Arc<rustls::ClientConfig>, Code> {
    static CONFIG: OnceCell<Arc<rustls::ClientConfig>> = OnceCell::const_new();
    CONFIG
        .get_or_try_init(|| async {
            let native = tokio::task::spawn_blocking(rustls_native_certs::load_native_certs)
                .await
                .ok();
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            if let Some(native) = native {
                roots.add_parsable_certificates(native.certs);
            }
            let config = rustls::ClientConfig::builder_with_provider(
                crate::direct::crypto_provider(),
            )
            .with_safe_default_protocol_versions()
            .map_err(|_| Code::Internal)?
            .with_root_certificates(roots)
            .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .await
        .cloned()
}

type Wire = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Signals = broadcast::Sender<(String, Vec<SocketAddr>)>;
type Reply = oneshot::Sender<Result<(), Code>>;

pub struct Link {
    pub id: String,
    pub member: String,
    pub direct: Arc<Direct>,
    pub server_ip: Ipv4Addr,
    control: mpsc::Sender<(Call, Reply)>,
    signals: Signals,
}

pub struct Session {
    pub member: String,
    pub token: Option<String>,
    pub is_admin: bool,
    pub admin_token: Option<String>,
    pub link: Arc<Link>,
    worker: Worker,
}

struct Worker {
    ws: Wire,
    probe: Option<(SocketAddrV4, Vec<u8>)>,
    stun: Option<String>,
    calls: mpsc::Receiver<(Call, Reply)>,
    heartbeat: Duration,
    lease: Duration,
}

struct PunchBurst {
    generation: u64,
    addresses: Vec<SocketAddr>,
    until: Instant,
    cancel: CancellationToken,
}

impl PunchBurst {
    fn begin(
        active: &mut HashMap<String, Self>,
        peer: &str,
        allowed: &Allowed,
        addresses: &[SocketAddr],
        now: Instant,
    ) -> Option<CancellationToken> {
        active.retain(|_, burst| now < burst.until && !burst.cancel.is_cancelled());
        let mut addresses = addresses.to_vec();
        addresses.sort_unstable();
        addresses.dedup();
        if let Some(previous) = active.get(peer) {
            if previous.generation == allowed.generation && previous.addresses == addresses {
                return None;
            }
            previous.cancel.cancel();
        } else if active.len() >= MAX_DEVICES {
            return None;
        }
        let cancel = allowed.cancel.child_token();
        active.insert(
            peer.to_owned(),
            Self {
                generation: allowed.generation,
                addresses,
                until: now + direct::punch_window(),
                cancel: cancel.clone(),
            },
        );
        Some(cancel)
    }
}

impl Link {
    #[cfg(test)]
    pub fn isolated(direct: Arc<Direct>) -> Arc<Self> {
        Arc::new(Self {
            id: "owner".into(),
            member: "owner".into(),
            direct,
            server_ip: Ipv4Addr::LOCALHOST,
            control: mpsc::channel(1).0,
            signals: broadcast::channel(1).0,
        })
    }

    pub async fn call(&self, call: Call) -> Result<(), Code> {
        // Pre-0.1.31 servers also speak protocol 1, but discard scope on both
        // publications and backups. Only scoped directories bind our own
        // device to the account authenticated in Welcome.
        let restricted = match &call {
            Call::Publish { service } => !service.scope.is_group(),
            Call::SaveProfile { profile } => profile.shares.iter().any(|s| !s.scope.is_group()),
            _ => false,
        };
        if restricted {
            let membership = &self.direct.membership;
            if !membership.is_fresh() {
                return Err(Code::NotConnected);
            }
            if !membership
                .peer(&self.id)
                .is_some_and(|me| !me.member.is_empty() && me.member == self.member)
            {
                return Err(Code::ScopeUnsupported);
            }
        }
        let (tx, rx) = oneshot::channel();
        self.control
            .try_send((call, tx))
            .map_err(|_| Code::NotConnected)?;
        timeout(Duration::from_secs(6), rx)
            .await
            .map_err(|_| Code::NotConnected)?
            .map_err(|_| Code::NotConnected)?
    }

    pub async fn candidates(&self, peer: &str) -> Result<Vec<SocketAddr>, Code> {
        for attempt in 0..2 {
            if attempt != 0 {
                tokio::time::sleep(Duration::from_millis(1200)).await;
            }
            let mut signals = self.signals.subscribe();
            self.call(Call::Punch {
                peer: peer.to_owned(),
            })
            .await?;
            let result = timeout(Duration::from_secs(2), async {
                loop {
                    match signals.recv().await {
                        Ok((id, addresses)) if id == peer => return Ok(addresses),
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => return Err(Code::NotConnected),
                    }
                }
            })
            .await;
            if let Ok(result) = result {
                let addresses = result?;
                if !addresses.is_empty() {
                    return Ok(addresses);
                }
                // The peer can have no publishable local candidate while its
                // reverse punch has already reached us. Let Direct consume the
                // authenticated punch inbox instead of discarding that path as
                // a signaling failure.
                if self.direct.has_punches() {
                    return Ok(Vec::new());
                }
            }
        }
        Err(Code::DirectFailed)
    }
}

impl Session {
    pub async fn connect(
        platform: &dyn Platform,
        log: &Log,
        addr: &Url,
        identity: Identity,
        credential: Credential,
        cancel: CancellationToken,
    ) -> Result<Self, Code> {
        let host = addr.host_str().ok_or(Code::Invalid)?;
        let port = addr.port_or_known_default().ok_or(Code::Invalid)?;
        let mut url = addr.join("/control").map_err(|_| Code::Invalid)?;
        url.set_scheme(if addr.scheme() == "https" {
            "wss"
        } else {
            "ws"
        })
        .map_err(|_| Code::Invalid)?;
        let (mut ws, server_ip) = timeout(Duration::from_secs(11), async {
            let addresses = match platform::resolve_ipv4(platform, host, port).await {
                Ok(addresses) => addresses,
                Err(err) => {
                    if let Some(reason) = err
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<platform::DnsReason>())
                    {
                        log.connect_failed(&format!("dns_error reason={}", reason.0));
                    } else {
                        log.connect_failed(&format!("dns_error kind={:?}", err.kind()));
                    }
                    return Err(Code::NotConnected);
                }
            };
            if addresses.is_empty() {
                log.connect_failed("dns_empty");
                return Err(Code::NotConnected);
            }
            let count = addresses.len().min(4);
            let mut last_tcp = Code::TargetTimeout;
            let mut connected = None;
            for target in addresses.into_iter().take(4) {
                match timeout(Duration::from_secs(3), platform::tcp(platform, target)).await {
                    Ok(Ok(conn)) => {
                        connected = Some((conn, *target.ip()));
                        break;
                    }
                    Ok(Err(code)) => last_tcp = code,
                    Err(_) => last_tcp = Code::TargetTimeout,
                }
            }
            let Some((tcp, ip)) = connected else {
                log.connect_failed(&format!("tcp count={count} err={last_tcp:?}"));
                return Err(Code::NotConnected);
            };
            #[cfg(target_os = "android")]
            let keepalive = socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(60))
                .with_interval(Duration::from_secs(15));
            #[cfg(not(target_os = "android"))]
            let keepalive = socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(30))
                .with_interval(Duration::from_secs(10));
            let _ = socket2::SockRef::from(&tcp).set_tcp_keepalive(&keepalive);
            let tls = if url.scheme() == "wss" {
                Some(Connector::Rustls(tls_client_config().await?))
            } else {
                Some(Connector::Plain)
            };
            let options = WebSocketConfig::default()
                .max_message_size(Some(MAX_FRAME))
                .max_frame_size(Some(MAX_FRAME));
            let (ws, _) = client_async_tls_with_config(url.as_str(), tcp, Some(options), tls)
                .await
                .map_err(|_| {
                    log.connect_failed("tls_ws");
                    Code::NotConnected
                })?;
            Ok((ws, ip))
        })
        .await
        .map_err(|_| {
            log.connect_failed("timeout");
            Code::NotConnected
        })??;
        let info = platform.device_info();
        #[cfg(target_os = "android")]
        let requested_heartbeat = Some(fesen_proto::MOBILE_HEARTBEAT_SECS);
        #[cfg(not(target_os = "android"))]
        let requested_heartbeat = None;
        send(
            &mut ws,
            log,
            "hello",
            None,
            &Hello {
                version: PROTOCOL,
                certificate: identity.cert.clone(),
                credential,
                machine_id: fesen_proto::valid_machine_id(&info.machine_id)
                    .then_some(info.machine_id),
                os: Some(info.os),
                heartbeat_secs: requested_heartbeat,
            },
        )
        .await?;
        let event = timeout(HEARTBEAT, ws.next()).await.map_err(|_| {
            log.connect_failed("welcome_timeout");
            Code::NotConnected
        })?;
        let text = match event {
            Some(Ok(Message::Text(text))) => text,
            Some(Err(err)) => {
                log.connect_failed(&format!("welcome_closed err={}", ws_error_detail(&err)));
                return Err(Code::NotConnected);
            }
            _ => {
                log.connect_failed("welcome_closed");
                return Err(Code::NotConnected);
            }
        };
        let (
            id,
            member,
            token,
            probe,
            udp_port,
            stun,
            is_admin,
            admin_token,
            heartbeat_secs,
            lease_secs,
        ) = match serde_json::from_str(&text).map_err(|_| Code::Invalid)? {
            Event::Welcome {
                device,
                member,
                token,
                probe,
                udp_port,
                stun,
                is_admin,
                admin_token,
                heartbeat_secs,
                lease_secs,
            } => (
                device,
                member,
                token,
                probe,
                udp_port,
                stun,
                is_admin,
                admin_token,
                heartbeat_secs,
                lease_secs,
            ),
            Event::Rejected { error } => return Err(error),
            _ => {
                log.connect_failed("welcome_unexpected");
                return Err(Code::NotConnected);
            }
        };
        let heartbeat = heartbeat_secs
            .map(|s| Duration::from_secs(u64::from(s.clamp(HEARTBEAT.as_secs() as u16, MAX_HEARTBEAT_SECS))))
            .unwrap_or_else(|| {
                if cfg!(target_os = "android") {
                    // Older servers drop silent clients at PRESENCE_TIMEOUT (48s);
                    // 24s stays safely inside 48s while cutting cellular wakes 3x.
                    HEARTBEAT * 3
                } else {
                    HEARTBEAT
                }
            });
        let lease = lease_secs
            .map(|s| Duration::from_secs(u64::from(s)).max(LEASE))
            .unwrap_or(LEASE);
        let probe = match (udp_port, probe.len()) {
            (0, _) => None,
            (_, 64) => Some((
                SocketAddrV4::new(server_ip, udp_port),
                [PROBE_PREFIX, probe.as_bytes()].concat(),
            )),
            _ => return Err(Code::Invalid),
        };
        let stun = stun.filter(|s| probe.is_none() && stun_endpoint(s).is_some());
        let direct =
            Direct::new(identity, platform, cancel, stun.is_some()).map_err(|err| {
                if let Some(udp_err) = err.downcast_ref::<direct::UdpBindError>() {
                    log.connect_failed(&format!(
                        "direct_udp kind={:?} os={:?}",
                        udp_err.0.kind(),
                        udp_err.0.raw_os_error()
                    ));
                    Code::NotConnected
                } else {
                    log.connect_failed("direct_init");
                    Code::Internal
                }
            })?;
        direct.membership.set_lease_duration(lease);
        let (control, calls) = mpsc::channel(64);
        let (signals, _) = broadcast::channel(64);
        let link = Arc::new(Link {
            id,
            member: member.clone(),
            direct,
            server_ip,
            control,
            signals,
        });
        Ok(Self {
            member,
            token,
            is_admin,
            admin_token,
            link,
            worker: Worker {
                ws,
                probe,
                stun,
                calls,
                heartbeat,
                lease,
            },
        })
    }

    pub fn spawn(self, core: Arc<Core>) {
        tokio::spawn(self.worker.run(core, self.link));
    }
}

fn ws_error_detail(err: &tokio_tungstenite::tungstenite::Error) -> String {
    use tokio_tungstenite::tungstenite::Error;
    match err {
        Error::ConnectionClosed | Error::AlreadyClosed => "closed".into(),
        Error::Io(io_err) => match io_err.raw_os_error() {
            Some(code) => format!("io({:?}/{code})", io_err.kind()),
            None => format!("io({:?})", io_err.kind()),
        },
        Error::Tls(_) => "tls".into(),
        Error::Protocol(_) => "protocol".into(),
        Error::Capacity(_) => "capacity".into(),
        Error::WriteBufferFull(_) => "write_buf_full".into(),
        Error::Http(_) | Error::HttpFormat(_) => "http".into(),
        _ => "other".into(),
    }
}

async fn send(
    ws: &mut Wire,
    log: &Log,
    stage: &str,
    health: Option<&ControlHealth>,
    value: &impl serde::Serialize,
) -> Result<u64, Code> {
    let text = serde_json::to_string(value).map_err(|_| Code::Internal)?;
    let bytes = text.len() as u64;
    match timeout(Duration::from_secs(3), ws.send(Message::Text(text.into()))).await {
        Ok(Ok(())) => Ok(bytes),
        Ok(Err(err)) => {
            let detail = ws_error_detail(&err);
            let msg = match health {
                Some(h) => format!(
                    "ws_write_error stage={stage} err={detail} {}",
                    h.diag(Instant::now(), SystemTime::now())
                ),
                None => format!("ws_write_error stage={stage} err={detail}"),
            };
            log.record("WARN", "ctl", &msg);
            Err(Code::NotConnected)
        }
        Err(_) => {
            let msg = match health {
                Some(h) => format!(
                    "ws_write_timeout stage={stage} {}",
                    h.diag(Instant::now(), SystemTime::now())
                ),
                None => format!("ws_write_timeout stage={stage}"),
            };
            log.record("WARN", "ctl", &msg);
            Err(Code::NotConnected)
        }
    }
}

struct StunMapping {
    address: SocketAddrV4,
    started: Instant,
    wall: SystemTime,
}

#[derive(Default)]
struct StunCache {
    primary: Option<StunMapping>,
    alternate: Option<StunMapping>,
    last_query: Option<Instant>,
    wake_reset: Option<Instant>,
    alternate_reset: Option<Instant>,
}

impl StunCache {
    fn addresses(&self) -> [Option<SocketAddrV4>; 2] {
        let primary = self.primary.as_ref().map(|m| m.address);
        let alternate = self.alternate.as_ref().map(|m| m.address);
        match (primary, alternate) {
            (None, _) => [alternate, None],
            _ if primary == alternate => [primary, None],
            _ => [primary, alternate],
        }
    }

    fn observe(
        &mut self,
        started: Instant,
        wall: SystemTime,
        result: &direct::StunObservation,
    ) -> bool {
        // The first usable path and the completed lookup share a timestamp.
        // A wake must still reject both halves, even on a coarse clock.
        if self.last_query.is_some_and(|last| started < last)
            || self.wake_reset.is_some_and(|reset| started <= reset)
        {
            return false;
        }
        self.last_query = Some(started);
        // A miss neither erases nor renews a path. A secondary replacement
        // invalidates only its own in-flight reply, not the primary's.
        if let Some(address) = result.primary {
            self.primary = Some(StunMapping {
                address,
                started,
                wall,
            });
        }
        if let Some(address) = result.alternate
            && self.alternate_reset.is_none_or(|reset| started > reset)
        {
            self.alternate = Some(StunMapping {
                address,
                started,
                wall,
            });
        }
        true
    }

    fn refresh(&mut self, now: Instant, wall: SystemTime, wake: bool, secondary_changed: bool) {
        if wake {
            // Invalidate outstanding requests even if neither path has replied yet.
            *self = Self {
                wake_reset: Some(now),
                ..Self::default()
            };
            return;
        }
        if secondary_changed {
            self.alternate_reset = Some(now);
            self.alternate = None;
        }
        for slot in [&mut self.primary, &mut self.alternate] {
            if slot.as_ref().is_some_and(|m| {
                now.saturating_duration_since(m.started) >= HEARTBEAT * 4
                    || wall.duration_since(m.wall).unwrap_or_default() >= HEARTBEAT * 4
            }) {
                *slot = None;
            }
        }
    }
}

fn candidates(
    host: &[SocketAddrV4],
    observed: [Option<SocketAddrV4>; 2],
    ipv6: &[SocketAddrV6],
) -> Call {
    let private = |a: &SocketAddrV4| a.ip().is_private() || a.ip().is_link_local();
    // Keep both observed sockets, without displacing the first local path.
    let mut all = Vec::with_capacity(MAX_CANDIDATES);
    for &addr in host
        .iter()
        .take(1)
        .chain(observed.iter().flatten())
        .chain(host.iter().skip(1))
    {
        if all.len() == MAX_CANDIDATES {
            break;
        }
        if !all.contains(&addr) {
            all.push(addr);
        }
    }
    let (local, extra) = all.into_iter().partition(private);
    Call::Candidates {
        local,
        extra,
        ipv6: ipv6.to_vec(),
    }
}

const WAKE_WALL_JUMP: Duration = Duration::from_secs(15);
const CONTROL_PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const STUN_DNS_TTL: Duration = Duration::from_secs(300);
const STUN_MAX_BACKOFF: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TickDecision {
    Reconnect,
    Active {
        refresh_candidates: bool,
        send_ping: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    Wake,
    Idle,
}

impl Probe {
    fn name(self) -> &'static str {
        match self {
            Self::Wake => "wake",
            Self::Idle => "idle",
        }
    }
}

struct ControlHealth {
    heartbeat: Duration,
    lease: Duration,
    last_ping: Instant,
    last_ping_wall: SystemTime,
    last_wall: SystemTime,
    last_view_mono: Instant,
    last_view_wall: SystemTime,
    last_rx_mono: Instant,
    last_rx_wall: SystemTime,
    last_wall_jump: Duration,
    probe: Option<(Instant, Probe)>,
}

impl ControlHealth {
    #[cfg(test)]
    fn new(now_mono: Instant, now_wall: SystemTime) -> Self {
        Self::with_cadence(now_mono, now_wall, HEARTBEAT, LEASE)
    }

    fn with_cadence(
        now_mono: Instant,
        now_wall: SystemTime,
        heartbeat: Duration,
        lease: Duration,
    ) -> Self {
        Self {
            heartbeat,
            lease,
            last_ping: now_mono - heartbeat,
            last_ping_wall: now_wall.checked_sub(heartbeat).unwrap_or(now_wall),
            last_wall: now_wall,
            last_view_mono: now_mono,
            last_view_wall: now_wall,
            last_rx_mono: now_mono,
            last_rx_wall: now_wall,
            last_wall_jump: Duration::ZERO,
            probe: None,
        }
    }

    fn on_rx(&mut self, event: &Event, now_mono: Instant, now_wall: SystemTime) {
        self.last_rx_mono = now_mono;
        self.last_rx_wall = now_wall;
        if matches!(event, Event::View { .. }) {
            self.last_view_mono = now_mono;
            self.last_view_wall = now_wall;
        }
        if matches!(event, Event::View { .. } | Event::Result { .. })
            || matches!(self.probe, Some((_, Probe::Idle)))
        {
            self.probe = None;
            self.last_wall_jump = Duration::ZERO;
        }
    }

    async fn probe_timeout(&self) -> Probe {
        if let Some((deadline, reason)) = self.probe {
            tokio::time::sleep_until(deadline).await;
            reason
        } else {
            std::future::pending().await
        }
    }

    fn defer_idle_probe(&mut self, busy: bool) -> bool {
        if busy && matches!(self.probe, Some((_, Probe::Idle))) {
            self.probe = None;
            self.last_wall_jump = Duration::ZERO;
            return true;
        }
        false
    }

    fn diag(&self, now_mono: Instant, now_wall: SystemTime) -> String {
        let view_m = now_mono
            .saturating_duration_since(self.last_view_mono)
            .as_secs();
        let view_w = now_wall
            .duration_since(self.last_view_wall)
            .unwrap_or_default()
            .as_secs();
        let rx_m = now_mono
            .saturating_duration_since(self.last_rx_mono)
            .as_secs();
        let rx_w = now_wall
            .duration_since(self.last_rx_wall)
            .unwrap_or_default()
            .as_secs();
        let ping_m = now_mono.saturating_duration_since(self.last_ping).as_secs();
        let jump = self.last_wall_jump.as_secs();
        let probe = self.probe.map_or("none", |(_, reason)| reason.name());
        format!(
            "view_age_m={view_m}s view_age_w={view_w}s rx_age_m={rx_m}s rx_age_w={rx_w}s ping_age_m={ping_m}s wall_jump={jump}s probe={probe}"
        )
    }

    fn on_tick(&mut self, now_mono: Instant, now_wall: SystemTime, busy: bool) -> TickDecision {
        let wall_jump = now_wall.duration_since(self.last_wall).unwrap_or_default();
        let view_stale = now_wall
            .duration_since(self.last_view_wall)
            .unwrap_or_default();
        self.last_wall = now_wall;
        if view_stale >= self.lease {
            self.last_wall_jump = wall_jump;
            return TickDecision::Reconnect;
        }
        let wake_jump = if self.heartbeat > HEARTBEAT {
            WAKE_WALL_JUMP.max(self.heartbeat + Duration::from_secs(12))
        } else {
            WAKE_WALL_JUMP
        };
        let idle_after = (self.heartbeat * 3)
            .min(
                self.lease
                    .saturating_sub(CONTROL_PROBE_TIMEOUT + Duration::from_secs(2)),
            )
            .max(HEARTBEAT * 3);
        let woke = wall_jump > wake_jump;
        // The server sends a View every heartbeat and replies to Ping. Probe
        // a silent link early; a live reply still cannot renew the View lease.
        self.defer_idle_probe(busy || woke);
        let idle = !busy
            && (now_mono.saturating_duration_since(self.last_rx_mono) >= idle_after
                || now_wall
                    .duration_since(self.last_rx_wall)
                    .unwrap_or_default()
                    >= idle_after);
        // A View can arrive before the first tick after wake. It confirms
        // liveness, but the old NAT bindings must still be invalidated.
        let probe_due = self.probe.is_none() && (woke && view_stale > wake_jump || idle);
        if probe_due {
            self.last_wall_jump = wall_jump;
            self.probe = Some((
                now_mono + CONTROL_PROBE_TIMEOUT,
                if woke { Probe::Wake } else { Probe::Idle },
            ));
        }
        let ping_due = probe_due
            || now_mono.saturating_duration_since(self.last_ping) >= self.heartbeat
            || now_wall
                .duration_since(self.last_ping_wall)
                .unwrap_or_default()
                >= self.heartbeat;
        if ping_due {
            self.last_ping = now_mono;
            self.last_ping_wall = now_wall;
        }
        TickDecision::Active {
            refresh_candidates: woke,
            send_ping: ping_due,
        }
    }
}

impl Worker {
    async fn run(mut self, core: Arc<Core>, link: Arc<Link>) {
        link.direct.set_log(core.log.clone());
        let mut pending: HashMap<u64, (Instant, Reply)> = HashMap::new();
        let mut punches = HashMap::new();
        let mut seq = 1u64;
        let tick_every = if self.heartbeat > HEARTBEAT {
            self.heartbeat
        } else {
            HEARTBEAT / 2
        };
        let mut registered = interval(tick_every);
        registered.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut health =
            ControlHealth::with_cadence(Instant::now(), SystemTime::now(), self.heartbeat, self.lease);
        let mut host = link.direct.candidates(core.network().addresses);
        let mut local_ipv6 = link.direct.candidates6();
        let initial_platform_v6: Vec<_> = core
            .platform
            .ipv6_addresses()
            .into_iter()
            .filter(|ip| (ip.octets()[0] & 0xe0) == 0x20)
            .collect();
        if !initial_platform_v6.is_empty() && !link.direct.has_ipv6() {
            core.log
                .record("WARN", "ctl", "ipv6 udp unavailable at connect");
        }
        let discovery = if self.probe.is_some() {
            "probe"
        } else if self.stun.is_some() {
            "stun"
        } else {
            "off"
        };
        let mut candidate_ticks: u8 = 0;
        let mut mappings = StunCache::default();
        let mut last_issue = None;
        let mut stun_misses = 0u8;
        let (observed, mut observations) = mpsc::channel(1);
        let (refresh, mut refreshes) = mpsc::channel::<()>(1);
        let stun_demand = Arc::new(AtomicBool::new(false));
        let stun_wake = Arc::new(AtomicBool::new(false));
        let request_stun = |demand: bool, wake: bool| {
            if demand {
                stun_demand.store(true, Ordering::Release);
            }
            if wake {
                stun_wake.store(true, Ordering::Release);
            }
            let _ = refresh.try_send(());
        };
        if let Some(stun) = self.stun.take() {
            let direct = link.direct.clone();
            let platform = core.platform.clone();
            let core_ref = core.clone();
            let demand_flag = stun_demand.clone();
            let wake_flag = stun_wake.clone();
            tokio::spawn(async move {
                let mut next: Option<Instant> = Some(Instant::now());
                let mut earliest = Instant::now();
                let mut initial = true;
                let mut failures: u32 = 0;
                let mut cached_dns: Option<(Instant, SystemTime, Vec<SocketAddrV4>)> = None;
                loop {
                    let triggered = tokio::select! {
                        _ = direct.cancel.cancelled() => break,
                        _ = async {
                            if let Some(deadline) = next {
                                tokio::time::sleep_until(deadline).await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => false,
                        Some(()) = refreshes.recv() => true,
                    };
                    // New punches may follow a NAT rebind. Coalesce concurrent
                    // requests and bound the extra work for a busy publisher.
                    tokio::select! {
                        _ = direct.cancel.cancelled() => break,
                        _ = tokio::time::sleep_until(earliest) => {}
                    }
                    let demand = demand_flag.swap(false, Ordering::AcqRel);
                    let wake = wake_flag.swap(false, Ordering::AcqRel);
                    let sharing = core_ref.is_sharing();
                    if !triggered && !initial && !demand && !wake && !sharing {
                        next = None;
                        continue;
                    }
                    let started = Instant::now();
                    let wall = SystemTime::now();
                    earliest = started + Duration::from_secs(1);
                    if wake {
                        cached_dns = None;
                        failures = 0;
                    } else if demand {
                        failures = 0;
                    }
                    // Keep secondary (e.g. cellular) quiet on background ticks;
                    // probe it only on explicit demand or initial share restore.
                    let include_alternate = demand || (initial && sharing);
                    let cached_servers = cached_dns.as_ref().and_then(|(at, at_wall, list)| {
                        (started.saturating_duration_since(*at) < STUN_DNS_TTL
                            && wall.duration_since(*at_wall).unwrap_or_default() < STUN_DNS_TTL)
                            .then(|| list.clone())
                    });
                    let servers = match cached_servers {
                        Some(list) => Ok(list),
                        None => tokio::select! {
                            _ = direct.cancel.cancelled() => break,
                            res = direct.resolve_stun(&*platform, &stun) => res,
                        },
                    };
                    let result = match servers {
                        Ok(list) => {
                            let needs_store = cached_dns.as_ref().is_none_or(|(at, at_wall, _)| {
                                started.saturating_duration_since(*at) >= STUN_DNS_TTL
                                    || wall.duration_since(*at_wall).unwrap_or_default()
                                        >= STUN_DNS_TTL
                            });
                            if needs_store {
                                cached_dns = Some((started, wall, list.clone()));
                            }
                            tokio::select! {
                                _ = direct.cancel.cancelled() => break,
                                result = direct.discover_servers(&list, include_alternate, |partial| {
                                    let _ = observed.try_send((started, wall, partial));
                                }) => result,
                            }
                        }
                        Err(issue) => {
                            cached_dns = None;
                            direct::StunObservation {
                                primary: None,
                                alternate: None,
                                issue: Some(issue),
                            }
                        }
                    };
                    initial = false;
                    let primary_ok = result.primary.is_some();
                    if primary_ok {
                        failures = 0;
                    } else {
                        failures = failures.saturating_add(1);
                        cached_dns = None;
                    }
                    // Keep STUN warm only while sharing. Clients refresh on
                    // punch/publish demand so idle phones can sleep cleanly.
                    next = if sharing || demand {
                        let delay = if primary_ok {
                            HEARTBEAT * 2
                        } else {
                            (HEARTBEAT * 2 * (1u32 << failures.min(4))).min(STUN_MAX_BACKOFF)
                        };
                        Some(started + delay)
                    } else {
                        None
                    };
                    if observed.send((started, wall, result)).await.is_err() {
                        break;
                    }
                }
            });
        } else {
            drop(observed);
            drop(refreshes);
        }
        if let Some((server, probe)) = &self.probe {
            link.direct.probe(probe, *server);
        }
        let result = async {
            let init = candidates(&host, mappings.addresses(), &local_ipv6);
            core.log.record_info("ctl", || {
                format!("candidates init discovery={discovery} host={host:?} v6={local_ipv6:?}")
            });
            let n = send(&mut self.ws, &core.log, "candidates_init", Some(&health), &Request { seq: 0, call: init }).await?;
            core.traffic.add_control_tx(n);
            loop {
                tokio::select! {
                    biased;
                    _ = link.direct.cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep_until(health.last_view_mono + self.lease) => {
                        core.log.record(
                            "WARN",
                            "ctl",
                            &format!(
                                "control lease expired; reconnecting {}",
                                health.diag(Instant::now(), SystemTime::now())
                            ),
                        );
                        return Err(Code::NotConnected);
                    }
                    probe = health.probe_timeout() => {
                        // An open may have completed since the last tick. Never
                        // defer just because clients are still retrying.
                        if health.defer_idle_probe(core.traffic.has_established()) {
                            continue;
                        }
                        core.log.record(
                            "WARN",
                            "ctl",
                            &format!(
                                "{} probe timeout; reconnecting {}",
                                probe.name(),
                                health.diag(Instant::now(), SystemTime::now())
                            ),
                        );
                        return Err(Code::NotConnected);
                    }
                    data = self.ws.next() => {
                        let message = match data {
                            Some(Ok(message)) => message,
                            Some(Err(err)) => {
                                core.log.record(
                                    "WARN",
                                    "ctl",
                                    &format!(
                                        "control ws read failed err={}; reconnecting {}",
                                        ws_error_detail(&err),
                                        health.diag(Instant::now(), SystemTime::now())
                                    ),
                                );
                                return Err(Code::NotConnected);
                            }
                            None => {
                                core.log.record(
                                    "WARN",
                                    "ctl",
                                    &format!(
                                        "control ws closed; reconnecting {}",
                                        health.diag(Instant::now(), SystemTime::now())
                                    ),
                                );
                                return Err(Code::NotConnected);
                            }
                        };
                        match message {
                            Message::Text(text) => {
                                core.traffic.add_control_rx(text.len() as u64);
                                let event = serde_json::from_str::<Event>(&text).map_err(|_| Code::Invalid)?;
                                health.on_rx(&event, Instant::now(), SystemTime::now());
                                match event {
                                Event::View { view } => {
                                    core.update_view(&link, view);
                                }
                                Event::Sync { prefs, profiles } => {
                                    core.update_sync(&link, prefs, profiles);
                                }
                                Event::Result { seq, error } => {
                                    if let Some((_, ret)) = pending.remove(&seq) {
                                        let _ = ret.send(error.map_or(Ok(()), Err));
                                    }
                                }
                                Event::Punch { peer, generation, candidates, ipv6 } => {
                                    if candidates.len() <= MAX_CANDIDATES + 1
                                        && ipv6.len() <= MAX_IPV6_CANDIDATES
                                        && let Some(allowed) = link.direct.membership.peer(&peer)
                                        && generation.is_none_or(|g| g == allowed.generation)
                                    {
                                        let addresses: Vec<_> = candidates.into_iter().filter(|&a| candidate(a)
                                            || (self.probe.is_some() && link.server_ip.is_loopback()
                                                && a.ip().is_loopback() && a.port() != 0))
                                            .map(SocketAddr::V4)
                                            .chain(ipv6.into_iter().filter(|&a| candidate6(a)).map(SocketAddr::V6))
                                            .collect();
                                        if let Some(cancel) = PunchBurst::begin(
                                            &mut punches, &peer, &allowed, &addresses, Instant::now(),
                                        ) {
                                            if let Some((server, probe)) = &self.probe {
                                                link.direct.probe(probe, *server);
                                            }
                                            request_stun(true, false);
                                            core.log.record_info("direct", || {
                                                format!("punch peer={:.8} generation={generation:?} addrs={addresses:?}", peer)
                                            });
                                            link.direct.punch(&addresses, cancel);
                                        }
                                        // Every caller still receives its signaling reply.
                                        let _ = link.signals.send((peer, addresses));
                                    }
                                },
                                Event::Revoked | Event::Rejected { error: Code::DeviceRevoked } => return Err(Code::DeviceRevoked),
                                Event::Rejected { error: Code::Unauthorized } => return Err(Code::Unauthorized),
                                _ => return Err(Code::Invalid),
                                }
                            }
                            Message::Ping(_) | Message::Pong(_) => {},
                            _ => {
                                core.log.record("WARN", "ctl", "control ws unexpected message; reconnecting");
                                return Err(Code::NotConnected);
                            }
                        }
                    }
                    Some((started, wall, result)) = observations.recv() => {
                        let before = mappings.addresses();
                        // A completed lookup can be queued across sleep, ahead of the wake tick.
                        if started.elapsed() > WAKE_WALL_JUMP || wall.elapsed().unwrap_or_default() > WAKE_WALL_JUMP {
                            stun_wake.store(true, Ordering::Release);
                            if core.is_sharing() {
                                request_stun(true, true);
                            }
                            continue;
                        }
                        if !mappings.observe(started, wall, &result) {
                            continue;
                        }
                        mappings.refresh(Instant::now(), SystemTime::now(), false, false);
                        let mapped = mappings.addresses();
                        // A single missed reply or a working fallback isn't an outage.
                        if mapped[0].is_some() {
                            if stun_misses >= 3 {
                                core.log.transition("stun", "mapping restored".into());
                            }
                            stun_misses = 0;
                        } else if let Some(reason) = &result.issue {
                            stun_misses = stun_misses.saturating_add(1);
                            if stun_misses == 3 {
                                core.log.record("WARN", "stun", &format!("no mapping reason={reason}"));
                            }
                        }
                        if before != mapped || last_issue != result.issue {
                            core.log.record_info("ctl", || format!("stun observed={mapped:?} status={}", result.issue.as_deref().unwrap_or("ok")));
                            last_issue = result.issue;
                        }
                        if before != mapped {
                            let n = send(&mut self.ws, &core.log, "candidates_stun", Some(&health), &Request { seq: 0, call: candidates(&host, mapped, &local_ipv6) }).await?;
                            core.traffic.add_control_tx(n);
                        }
                    }
                    _ = registered.tick() => {
                        let (refresh_candidates, send_ping) = match health.on_tick(Instant::now(), SystemTime::now(), core.traffic.has_established()) {
                            TickDecision::Reconnect => {
                                core.log.record(
                                    "WARN",
                                    "ctl",
                                    &format!(
                                        "wall view expired; reconnecting {}",
                                        health.diag(Instant::now(), SystemTime::now())
                                    ),
                                );
                                return Err(Code::NotConnected);
                            }
                            TickDecision::Active {
                                refresh_candidates,
                                send_ping,
                            } => (refresh_candidates, send_ping),
                        };
                        if send_ping {
                            let n = send(&mut self.ws, &core.log, "ping", Some(&health), &Request { seq: 0, call: Call::Ping }).await?;
                            core.traffic.add_control_tx(n);
                        }
                        if let Some((server, probe)) = &self.probe
                            && (core.is_sharing() || refresh_candidates)
                        {
                            link.direct.probe(probe, *server);
                        }
                        let secondary_changed = link.direct.refresh_alternate(&*core.platform);
                        if refresh_candidates || secondary_changed {
                            stun_misses = 0;
                        }
                        let before = mappings.addresses();
                        mappings.refresh(Instant::now(), SystemTime::now(), refresh_candidates, secondary_changed);
                        let mapped = mappings.addresses();
                        let changed = before != mapped;
                        if changed {
                            core.log.record_info("ctl", || format!("stun retained={mapped:?} secondary_changed={secondary_changed} wake={refresh_candidates}"));
                        }
                        if refresh_candidates {
                            stun_wake.store(true, Ordering::Release);
                        }
                        if core.is_sharing() && (secondary_changed || changed || refresh_candidates) {
                            request_stun(secondary_changed || refresh_candidates, refresh_candidates);
                        }
                        candidate_ticks = candidate_ticks.wrapping_add(1);
                        if secondary_changed || changed || refresh_candidates || candidate_ticks >= 6 {
                            candidate_ticks = 0;
                            let next_host = link.direct.candidates(core.network().addresses);
                            let platform_v6: Vec<_> = core
                                .platform
                                .ipv6_addresses()
                                .into_iter()
                                .filter(|ip| (ip.octets()[0] & 0xe0) == 0x20)
                                .collect();
                            let next_v6 = if link.direct.has_ipv6() {
                                link.direct.refresh_ipv6(platform_v6)
                            } else if initial_platform_v6.is_empty() && !platform_v6.is_empty() {
                                core.log.record("INFO", "ctl", "ipv6 candidates appeared; reconnecting direct");
                                return Err(Code::NotConnected);
                            } else {
                                Vec::new()
                            };
                            if refresh_candidates || secondary_changed || next_host != host || next_v6 != local_ipv6 {
                                core.paths_changed(&link);
                            }
                            if changed || next_host != host || next_v6 != local_ipv6 {
                                host = next_host;
                                local_ipv6 = next_v6;
                                let n = send(&mut self.ws, &core.log, "candidates_tick", Some(&health), &Request { seq: 0, call: candidates(&host, mapped, &local_ipv6) }).await?;
                                core.traffic.add_control_tx(n);
                            }
                        }
                        pending.retain(|_, (sent, _)| sent.elapsed() < Duration::from_secs(7));
                    }
                    Some((call, ret)) = self.calls.recv() => {
                        if ret.is_closed() { continue; }
                        if matches!(&call, Call::Publish { .. } | Call::Punch { .. }) {
                            if let Some((server, probe)) = &self.probe {
                                link.direct.probe(probe, *server);
                            }
                            request_stun(true, false);
                        }
                        let n = send(&mut self.ws, &core.log, "call", Some(&health), &Request { seq, call }).await?;
                        core.traffic.add_control_tx(n);
                        pending.insert(seq, (Instant::now(), ret));
                        seq = seq.wrapping_add(1).max(1);
                    }
                }
            }
        }.await;
        link.direct.close();
        core.link_ended(&link, result.err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_paths_renew_and_expire_independently_on_either_clock() {
        let mut cache = StunCache::default();
        let t = Instant::now();
        let w = SystemTime::UNIX_EPOCH;
        let a = Some("192.0.2.1:4001".parse().unwrap());
        let b = Some("198.51.100.1:4002".parse().unwrap());
        let c = Some("198.51.100.1:4003".parse().unwrap());
        let reply = |primary, alternate| direct::StunObservation {
            primary,
            alternate,
            issue: None,
        };

        assert!(cache.observe(t, w, &reply(a, None)));
        assert!(cache.observe(t, w, &reply(a, b)));
        cache.observe(t + HEARTBEAT, w + HEARTBEAT, &reply(None, c));
        assert_eq!(cache.addresses(), [a, c]);
        cache.observe(t + HEARTBEAT * 2, w + HEARTBEAT * 2, &reply(a, None));
        cache.observe(t + HEARTBEAT * 3, w + HEARTBEAT * 3, &reply(None, None));
        assert_eq!(cache.addresses(), [a, c]);
        cache.refresh(t + HEARTBEAT * 5, w, false, false);
        assert_eq!(cache.addresses(), [a, None]);
        cache.refresh(t + HEARTBEAT * 5, w + HEARTBEAT * 6, false, false);
        assert_eq!(cache.addresses(), [None, None]);
    }

    #[test]
    fn stun_ignores_old_replies_across_swap_and_wake_even_when_empty() {
        let mut cache = StunCache::default();
        let t = Instant::now();
        let w = SystemTime::UNIX_EPOCH;
        let a = Some("192.0.2.1:4001".parse().unwrap());
        let b = Some("198.51.100.1:4002".parse().unwrap());
        let reply = |primary, alternate| direct::StunObservation {
            primary,
            alternate,
            issue: None,
        };

        cache.observe(t, w, &reply(a, a));
        assert_eq!(cache.addresses(), [a, None]);
        cache.refresh(t + HEARTBEAT * 2, w, false, true);
        assert_eq!(cache.addresses(), [a, None]);
        cache.observe(t + HEARTBEAT, w, &reply(b, a));
        assert_eq!(cache.addresses(), [b, None]);
        cache.observe(t + HEARTBEAT * 3, w, &reply(None, a));
        assert_eq!(cache.addresses(), [b, a]);
        assert!(!cache.observe(t, w, &reply(a, b)));
        cache.refresh(t + HEARTBEAT * 4, w, true, false);
        cache.refresh(t + HEARTBEAT * 6, w, true, false);
        assert!(!cache.observe(t + HEARTBEAT * 5, w, &reply(a, b)));
        assert!(!cache.observe(t + HEARTBEAT * 6, w, &reply(a, b)));
        assert_eq!(cache.addresses(), [None, None]);
        cache.observe(t + HEARTBEAT * 7, w, &reply(None, b));
        assert_eq!(cache.addresses(), [b, None]);
    }

    #[test]
    fn candidates_keep_first_host_and_both_distinct_mappings_within_limit() {
        let host: Vec<_> = (1..=MAX_CANDIDATES)
            .map(|p| SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), p as u16))
            .collect();
        let a = "198.51.100.1:4002".parse().unwrap();
        let b = host[MAX_CANDIDATES - 1];
        let Call::Candidates { extra, .. } = candidates(&host, [Some(a), Some(b)], &[]) else {
            unreachable!()
        };
        assert_eq!(&extra[..3], &[host[0], a, b]);
        assert_eq!(extra.len(), MAX_CANDIDATES);
    }

    #[tokio::test]
    async fn quiet_control_probes_once_and_responses_do_not_renew_view() {
        let t = Instant::now() - HEARTBEAT * 4;
        let w = SystemTime::UNIX_EPOCH;
        let mut health = ControlHealth::new(t, w);
        for i in 0..6 {
            let delay = HEARTBEAT * i / 2;
            health.on_tick(t + delay, w + delay, false);
            assert!(health.probe.is_none());
        }
        let t1 = t + HEARTBEAT * 3;
        let w1 = w + HEARTBEAT * 3;
        assert_eq!(
            health.on_tick(t1, w1, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true
            },
        );
        health.on_tick(t1 + HEARTBEAT / 2, w1 + HEARTBEAT / 2, false);
        assert_eq!(
            health.probe,
            Some((t1 + CONTROL_PROBE_TIMEOUT, Probe::Idle))
        );
        assert_eq!(health.probe_timeout().await, Probe::Idle);
        health.on_rx(
            &Event::Result {
                seq: 0,
                error: None,
            },
            t1 + HEARTBEAT,
            w1 + HEARTBEAT,
        );
        assert!(health.probe.is_none());
        assert_eq!(
            health.on_tick(t + LEASE, w + LEASE, false),
            TickDecision::Reconnect
        );
    }

    #[test]
    fn pending_retries_do_not_suppress_idle_probe_but_an_idle_open_does() {
        use crate::traffic::{FlowKind, FlowSpec, TrafficTracker};
        let dir = tempfile::tempdir().unwrap();
        let tracker = Arc::new(TrafficTracker::new(Arc::new(Log::new(dir.path()))));
        let register = || tracker.register(FlowSpec {
            kind: FlowKind::OutboundForward,
            service: "svc".into(),
            peer_id: "peer".into(),
            peer_member: String::new(),
            src_port: None,
            target: "192.0.2.10:80".parse().unwrap(),
            local_port: None,
            cancel: CancellationToken::new(),
        });
        let mut opening = register();
        let t = Instant::now();
        let w = SystemTime::UNIX_EPOCH;
        let mut health = ControlHealth::new(t, w);
        for i in 1..=3 {
            let _retry = register();
            let elapsed = HEARTBEAT * i;
            health.on_tick(t + elapsed, w + elapsed, tracker.has_established());
        }
        assert_eq!(health.probe, Some((t + HEARTBEAT * 3 + CONTROL_PROBE_TIMEOUT, Probe::Idle)));
        assert!(!health.defer_idle_probe(tracker.has_established()));
        let (_client, server) = tokio::io::duplex(64);
        let _stream = opening.wrap(server);
        assert!(health.defer_idle_probe(tracker.has_established()));
        assert_eq!(
            health.on_tick(t + LEASE, w + LEASE, tracker.has_established()),
            TickDecision::Reconnect
        );
    }

    #[test]
    fn established_flows_suppress_idle_probe_before_and_during_the_deadline() {
        let t = Instant::now();
        let w = SystemTime::UNIX_EPOCH;
        let mut health = ControlHealth::new(t, w);
        for i in 1..=4 {
            health.on_tick(t + HEARTBEAT * i, w + HEARTBEAT * i, true);
            assert!(health.probe.is_none());
        }
        let elapsed = HEARTBEAT * 4 + HEARTBEAT / 2;
        assert_eq!(
            health.on_tick(t + elapsed, w + elapsed, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true
            },
        );
        assert!(health.defer_idle_probe(true));
        assert!(health.probe.is_none());
        assert_eq!(
            health.on_tick(t + LEASE, w + LEASE, true),
            TickDecision::Reconnect
        );
    }

    #[test]
    fn punch_bursts_coalesce_only_for_the_same_peer_session_and_candidates() {
        let mut active = HashMap::new();
        let mut peer = Allowed {
            certificate: Arc::from([1]),
            generation: 1,
            cancel: CancellationToken::new(),
            member: String::new(),
        };
        let now = Instant::now();
        let a = "192.0.2.1:4040".parse().unwrap();
        let b = "198.51.100.2:5050".parse().unwrap();
        let first = PunchBurst::begin(&mut active, "phone", &peer, &[a, b], now).unwrap();
        let other = PunchBurst::begin(&mut active, "other", &peer, &[a, b], now).unwrap();
        let retry = now + direct::punch_window();
        let before = retry - Duration::from_millis(1);
        assert!(PunchBurst::begin(&mut active, "phone", &peer, &[b, a, b], before).is_none());
        assert!(!first.is_cancelled());
        let changed = PunchBurst::begin(&mut active, "phone", &peer, &[b], before).unwrap();
        assert!(first.is_cancelled());
        assert!(!other.is_cancelled());
        peer.generation += 1;
        let next = PunchBurst::begin(&mut active, "phone", &peer, &[b], before).unwrap();
        assert!(changed.is_cancelled());
        assert!(!next.is_cancelled());
        assert!(PunchBurst::begin(&mut active, "other", &peer, &[], retry).is_some());
        assert!(PunchBurst::begin(&mut active, "other", &peer, &[], retry).is_none());
        assert!(PunchBurst::begin(&mut active, "other", &peer, &[], retry + direct::punch_window()).is_some());
        assert_eq!(active.len(), 1);
        peer.cancel.cancel();
        assert!(next.is_cancelled());
    }

    #[test]
    fn first_view_after_wake_keeps_control_but_refreshes_nat_bindings() {
        let t = Instant::now();
        let w = SystemTime::UNIX_EPOCH;
        let mut health = ControlHealth::new(t, w);
        let awake = w + HEARTBEAT * 4;
        health.on_rx(
            &Event::View {
                view: Default::default(),
            },
            t,
            awake,
        );
        assert!(matches!(
            health.on_tick(t, awake, false),
            TickDecision::Active {
                refresh_candidates: true,
                ..
            }
        ));
        assert_eq!(health.probe, None);
    }

    #[test]
    fn wall_jump_triggers_wake_probe_and_recovers_on_pong_without_disconnect() {
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut health = ControlHealth::new(t0, w0);

        // Simulated 28s Android background CPU freeze where monotonic clock barely ticked.
        let t1 = t0 + Duration::from_secs(2);
        let w1 = w0 + Duration::from_secs(28);
        assert_eq!(
            health.on_tick(t1, w1, true),
            TickDecision::Active {
                refresh_candidates: true,
                send_ping: true,
            }
        );
        assert_eq!(
            health.probe,
            Some((t1 + CONTROL_PROBE_TIMEOUT, Probe::Wake))
        );
        assert!(!health.defer_idle_probe(true));
        health.on_tick(t1 + HEARTBEAT / 2, w1 + HEARTBEAT / 2, true);
        assert_eq!(health.last_wall_jump, Duration::from_secs(28));

        // Server answers Ping (Event::Result) -> clears wake probe without reconnecting.
        health.on_rx(
            &Event::Result {
                seq: 0,
                error: None,
            },
            t1 + HEARTBEAT / 2,
            w1 + HEARTBEAT / 2,
        );
        assert_eq!(health.probe, None);
        assert_eq!(health.last_view_wall, w0);
    }

    #[test]
    fn frozen_monotonic_clock_still_pings_on_wall_heartbeat_and_expires_past_lease() {
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000);
        let mut health = ControlHealth::new(t0, w0);
        assert_eq!(
            health.on_tick(t0, w0, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );

        // Two consecutive 12s sleeps (< WAKE_WALL_JUMP) with frozen monotonic clock (1s each):
        let t1 = t0 + Duration::from_secs(1);
        let w1 = w0 + Duration::from_secs(12);
        assert_eq!(
            health.on_tick(t1, w1, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );
        assert_eq!(health.probe, None);

        // A new View restores the control lease, even if the monotonic clock froze.
        let w2 = w1 + Duration::from_secs(2);
        health.on_rx(
            &Event::View {
                view: Default::default(),
            },
            t1 + Duration::from_secs(1),
            w2,
        );
        assert_eq!(
            health.on_tick(t1 + Duration::from_secs(1), w2, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: false,
            }
        );

        // Sleeping past LEASE (60s) with no View must reconnect immediately.
        assert_eq!(
            health.on_tick(
                t1 + Duration::from_secs(2),
                w2 + LEASE + Duration::from_secs(1),
                true
            ),
            TickDecision::Reconnect
        );
    }

    #[test]
    fn backwards_wall_clock_jump_falls_back_to_monotonic_heartbeat() {
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000);
        let mut health = ControlHealth::new(t0, w0);
        assert_eq!(
            health.on_tick(t0, w0, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );

        // NTP step backwards by 5 minutes: no false wake, still pings when monotonic >= HEARTBEAT.
        let t1 = t0 + HEARTBEAT;
        let w_back = w0 - Duration::from_secs(300);
        assert_eq!(
            health.on_tick(t1, w_back, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );
        assert_eq!(health.probe, None);
    }

    #[test]
    fn ws_error_detail_includes_io_kind_and_os_code() {
        use tokio_tungstenite::tungstenite::Error;
        let synthetic = Error::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe"));
        assert_eq!(ws_error_detail(&synthetic), "io(BrokenPipe)");
        #[cfg(unix)]
        let raw_code = libc::ECONNRESET;
        #[cfg(windows)]
        let raw_code = 10054;
        let os_err = Error::Io(std::io::Error::from_raw_os_error(raw_code));
        assert_eq!(
            ws_error_detail(&os_err),
            format!("io({:?}/{raw_code})", os_err_kind(raw_code))
        );
        assert_eq!(ws_error_detail(&Error::ConnectionClosed), "closed");
    }

    fn os_err_kind(code: i32) -> std::io::ErrorKind {
        std::io::Error::from_raw_os_error(code).kind()
    }

    #[test]
    fn mobile_cadence_avoids_false_wake_and_honors_negotiated_lease() {
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000);
        let hb = Duration::from_secs(45);
        let lease = Duration::from_secs(150);
        let mut health = ControlHealth::with_cadence(t0, w0, hb, lease);

        // Normal 45s tick must ping without triggering a Wake probe.
        let t1 = t0 + hb;
        let w1 = w0 + hb;
        assert_eq!(
            health.on_tick(t1, w1, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );
        assert_eq!(health.probe, None);

        // Renew via View at 90s (well beyond desktop 60s LEASE, within 150s mobile lease).
        let t2 = t1 + hb;
        let w2 = w1 + hb;
        health.on_rx(
            &Event::View {
                view: Default::default(),
            },
            t2,
            w2,
        );
        assert_eq!(
            health.on_tick(t2, w2, false),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );
        assert_eq!(health.probe, None);

        // Expiring past negotiated 150s lease forces reconnect.
        assert_eq!(
            health.on_tick(t2 + lease, w2 + lease, false),
            TickDecision::Reconnect
        );
    }
}
