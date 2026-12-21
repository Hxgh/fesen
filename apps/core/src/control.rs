use crate::{
    direct::{self, Allowed, Direct},
    local::{Identity, Log},
    node::Core,
    platform::{self, Platform},
};
use futures_util::{SinkExt, StreamExt};
use fesen_proto::{
    Call, Code, Credential, Event, HEARTBEAT, Hello, LEASE, MAX_CANDIDATES, MAX_DEVICES, MAX_FRAME,
    MAX_IPV6_CANDIDATES, PROBE_PREFIX, PROTOCOL, Request, candidate, candidate6, stun_endpoint,
};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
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
            direct,
            server_ip: Ipv4Addr::LOCALHOST,
            control: mpsc::channel(1).0,
            signals: broadcast::channel(1).0,
        })
    }

    pub async fn call(&self, call: Call) -> Result<(), Code> {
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
                Err(_) => {
                    log.record("WARN", "ctl", "connect failed stage=dns_error");
                    return Err(Code::NotConnected);
                }
            };
            if addresses.is_empty() {
                log.record("WARN", "ctl", "connect failed stage=dns_empty");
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
                log.record(
                    "WARN",
                    "ctl",
                    &format!("connect failed stage=tcp count={count} err={last_tcp:?}"),
                );
                return Err(Code::NotConnected);
            };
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
                    log.record("WARN", "ctl", "connect failed stage=tls_ws");
                    Code::NotConnected
                })?;
            Ok((ws, ip))
        })
        .await
        .map_err(|_| {
            log.record("WARN", "ctl", "connect failed stage=timeout");
            Code::NotConnected
        })??;
        let info = platform.device_info();
        send(
            &mut ws,
            &Hello {
                version: PROTOCOL,
                certificate: identity.cert.clone(),
                credential,
                machine_id: fesen_proto::valid_machine_id(&info.machine_id)
                    .then_some(info.machine_id),
                os: Some(info.os),
            },
        )
        .await
        .inspect_err(|_| log.record("WARN", "ctl", "connect failed stage=hello_send"))?;
        let event = timeout(HEARTBEAT, ws.next()).await.map_err(|_| {
            log.record("WARN", "ctl", "connect failed stage=welcome_timeout");
            Code::NotConnected
        })?;
        let Some(Ok(Message::Text(text))) = event else {
            log.record("WARN", "ctl", "connect failed stage=welcome_closed");
            return Err(Code::NotConnected);
        };
        let (id, member, token, probe, udp_port, stun, is_admin, admin_token) =
            match serde_json::from_str(&text).map_err(|_| Code::Invalid)? {
                Event::Welcome {
                    device,
                    member,
                    token,
                    probe,
                    udp_port,
                    stun,
                    is_admin,
                    admin_token,
                } => (
                    device,
                    member,
                    token,
                    probe,
                    udp_port,
                    stun,
                    is_admin,
                    admin_token,
                ),
                Event::Rejected { error } => return Err(error),
                _ => {
                    log.record("WARN", "ctl", "connect failed stage=welcome_unexpected");
                    return Err(Code::NotConnected);
                }
            };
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
            Direct::new(identity, platform, cancel, stun.is_some()).map_err(|_| Code::Internal)?;
        let (control, calls) = mpsc::channel(64);
        let (signals, _) = broadcast::channel(64);
        let link = Arc::new(Link {
            id,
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
            },
        })
    }

    pub fn spawn(self, core: Arc<Core>) {
        tokio::spawn(self.worker.run(core, self.link));
    }
}

async fn send(ws: &mut Wire, value: &impl serde::Serialize) -> Result<u64, Code> {
    let text = serde_json::to_string(value).map_err(|_| Code::Internal)?;
    let bytes = text.len() as u64;
    timeout(Duration::from_secs(3), ws.send(Message::Text(text.into())))
        .await
        .map_err(|_| Code::NotConnected)?
        .map_err(|_| Code::NotConnected)?;
    Ok(bytes)
}

fn candidates(host: &[SocketAddrV4], observed: &[SocketAddrV4], ipv6: &[SocketAddrV6]) -> Call {
    let private = |a: &SocketAddrV4| a.ip().is_private() || a.ip().is_link_local();
    // Keep both observed sockets, without displacing the first local path.
    let mut all = Vec::with_capacity(MAX_CANDIDATES);
    for &addr in host
        .iter()
        .take(1)
        .chain(observed)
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
const WAKE_PROBE_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TickDecision {
    Reconnect,
    Active {
        refresh_candidates: bool,
        send_ping: bool,
    },
}

struct ControlHealth {
    last_ping: Instant,
    last_ping_wall: SystemTime,
    last_wall: SystemTime,
    last_view_wall: SystemTime,
    wake_probe_deadline: Option<Instant>,
}

impl ControlHealth {
    fn new(now_mono: Instant, now_wall: SystemTime) -> Self {
        Self {
            last_ping: now_mono - HEARTBEAT,
            last_ping_wall: now_wall.checked_sub(HEARTBEAT).unwrap_or(now_wall),
            last_wall: now_wall,
            last_view_wall: now_wall,
            wake_probe_deadline: None,
        }
    }

    fn on_view(&mut self, now_wall: SystemTime) {
        self.last_view_wall = now_wall;
        self.last_wall = now_wall;
        self.wake_probe_deadline = None;
    }

    fn on_result(&mut self) {
        self.wake_probe_deadline = None;
    }

    fn on_tick(&mut self, now_mono: Instant, now_wall: SystemTime) -> TickDecision {
        let wall_jump = now_wall.duration_since(self.last_wall).unwrap_or_default();
        let view_stale = now_wall
            .duration_since(self.last_view_wall)
            .unwrap_or_default();
        self.last_wall = now_wall;
        if view_stale > LEASE {
            return TickDecision::Reconnect;
        }
        let woke = wall_jump > WAKE_WALL_JUMP;
        if woke && self.wake_probe_deadline.is_none() {
            self.wake_probe_deadline = Some(now_mono + WAKE_PROBE_TIMEOUT);
        }
        let ping_due = woke
            || now_mono.saturating_duration_since(self.last_ping) >= HEARTBEAT
            || now_wall
                .duration_since(self.last_ping_wall)
                .unwrap_or_default()
                >= HEARTBEAT;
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
        let mut registered = interval(HEARTBEAT / 2);
        registered.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut expiry = Instant::now() + LEASE;
        let mut host = link.direct.candidates(core.network().addresses);
        let mut local_ipv6 = link.direct.candidates6();
        let initial_platform_v6: Vec<_> = core
            .platform
            .ipv6_addresses()
            .into_iter()
            .filter(|ip| (ip.octets()[0] & 0xe0) == 0x20)
            .collect();
        let mut health = ControlHealth::new(Instant::now(), SystemTime::now());
        let mut candidate_ticks: u8 = 0;
        let mut last_observation = Instant::now();
        let mut last_observation_wall = SystemTime::now();
        let (observed, mut observations) = mpsc::channel(1);
        let (refresh, mut refreshes) = mpsc::channel(1);
        if let Some(stun) = self.stun.take() {
            let direct = link.direct.clone();
            let platform = core.platform.clone();
            tokio::spawn(async move {
                let mut next = Instant::now();
                let mut earliest = next;
                loop {
                    tokio::select! {
                        _ = direct.cancel.cancelled() => break,
                        _ = tokio::time::sleep_until(next) => {}
                        Some(()) = refreshes.recv() => {}
                    }
                    // New punches may follow a NAT rebind. Coalesce concurrent
                    // requests and bound the extra work for a busy publisher.
                    tokio::select! {
                        _ = direct.cancel.cancelled() => break,
                        _ = tokio::time::sleep_until(earliest) => {}
                    }
                    let started = Instant::now();
                    earliest = started + Duration::from_secs(1);
                    let result = tokio::select! {
                        _ = direct.cancel.cancelled() => break,
                        result = direct.discover(&*platform, &stun) => result,
                    };
                    next = started
                        + if result.is_empty() {
                            HEARTBEAT
                        } else {
                            HEARTBEAT * 2
                        };
                    if observed.send((started, result)).await.is_err() {
                        break;
                    }
                }
            });
        } else {
            drop(observed);
        }
        let mut mapped: Vec<SocketAddrV4> = vec![];
        if let Some((server, probe)) = &self.probe {
            link.direct.probe(probe, *server);
        }
        let result = async {
            let init = candidates(&host, &[], &local_ipv6);
            core.log.record_info("ctl", || format!("candidates init host={host:?} v6={local_ipv6:?}"));
            let n = send(&mut self.ws, &Request { seq: 0, call: init }).await?;
            core.traffic.add_control_tx(n);
            loop {
                tokio::select! {
                    biased;
                    _ = link.direct.cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep_until(expiry) => {
                        core.log.record("WARN", "ctl", "control lease expired; reconnecting");
                        return Err(Code::NotConnected);
                    }
                    _ = async {
                        match health.wake_probe_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        core.log.record("WARN", "ctl", "system wake or control stall detected; reconnecting");
                        return Err(Code::NotConnected);
                    }
                    data = self.ws.next() => {
                        let message = match data {
                            Some(Ok(message)) => message,
                            Some(Err(_)) => {
                                core.log.record("WARN", "ctl", "control ws read failed; reconnecting");
                                return Err(Code::NotConnected);
                            }
                            None => {
                                core.log.record("WARN", "ctl", "control ws closed; reconnecting");
                                return Err(Code::NotConnected);
                            }
                        };
                        match message {
                            Message::Text(text) => {
                                core.traffic.add_control_rx(text.len() as u64);
                                match serde_json::from_str::<Event>(&text).map_err(|_| Code::Invalid)? {
                                Event::View { view } => {
                                    expiry = Instant::now() + LEASE;
                                    health.on_view(SystemTime::now());
                                    core.update_view(&link, view);
                                }
                                Event::Sync { prefs, profiles } => {
                                    core.update_sync(&link, prefs, profiles);
                                }
                                Event::Result { seq, error } => {
                                    health.on_result();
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
                                            let _ = refresh.try_send(());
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
                    Some((started, result)) = observations.recv() => {
                        if !result.is_empty() && started >= last_observation {
                            last_observation = started;
                            last_observation_wall = SystemTime::now();
                            if mapped == result {
                                continue;
                            }
                            mapped = result;
                            core.log.record_info("ctl", || format!("stun observed={mapped:?}"));
                            let n = send(&mut self.ws, &Request { seq: 0, call: candidates(&host, &mapped, &local_ipv6) }).await?;
                            core.traffic.add_control_tx(n);
                        }
                    }
                    _ = registered.tick() => {
                        let (refresh_candidates, send_ping) = match health.on_tick(Instant::now(), SystemTime::now()) {
                            TickDecision::Reconnect => {
                                core.log.record("WARN", "ctl", "system wake or control stall detected; reconnecting");
                                return Err(Code::NotConnected);
                            }
                            TickDecision::Active {
                                refresh_candidates,
                                send_ping,
                            } => (refresh_candidates, send_ping),
                        };
                        if let Some((server, probe)) = &self.probe {
                            link.direct.probe(probe, *server);
                        }
                        let secondary_changed = link.direct.refresh_alternate(&*core.platform);
                        let expired = !mapped.is_empty()
                            && (last_observation.elapsed() >= HEARTBEAT * 4
                                || last_observation_wall.elapsed().unwrap_or_default() >= HEARTBEAT * 4);
                        let wake_clear = refresh_candidates && !mapped.is_empty();
                        if secondary_changed || expired || wake_clear {
                            mapped.clear();
                            last_observation = Instant::now();
                            last_observation_wall = SystemTime::now();
                            core.log.record_info("ctl", || format!("cleared mappings secondary_changed={secondary_changed} expired={expired} wake={wake_clear}"));
                        }
                        if secondary_changed || expired || refresh_candidates {
                            let _ = refresh.try_send(());
                        }
                        candidate_ticks = candidate_ticks.wrapping_add(1);
                        if secondary_changed || expired || refresh_candidates || candidate_ticks >= 6 {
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
                            if secondary_changed || expired || wake_clear || next_host != host || next_v6 != local_ipv6 {
                                host = next_host;
                                local_ipv6 = next_v6;
                                let n = send(&mut self.ws, &Request { seq: 0, call: candidates(&host, &mapped, &local_ipv6) }).await?;
                                core.traffic.add_control_tx(n);
                            }
                        }
                        if send_ping {
                            let n = send(&mut self.ws, &Request { seq: 0, call: Call::Ping }).await?;
                            core.traffic.add_control_tx(n);
                        }
                        pending.retain(|_, (sent, _)| sent.elapsed() < Duration::from_secs(7));
                    }
                    Some((call, ret)) = self.calls.recv() => {
                        if ret.is_closed() { continue; }
                        let n = send(&mut self.ws, &Request { seq, call }).await?;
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
    fn punch_bursts_coalesce_only_for_the_same_peer_session_and_candidates() {
        let mut active = HashMap::new();
        let mut peer = Allowed {
            certificate: Arc::from([1]),
            generation: 1,
            cancel: CancellationToken::new(),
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
    fn wall_jump_triggers_wake_probe_and_recovers_on_pong_without_disconnect() {
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut health = ControlHealth::new(t0, w0);

        // Simulated 28s Android background CPU freeze where monotonic clock barely ticked.
        let t1 = t0 + Duration::from_secs(2);
        let w1 = w0 + Duration::from_secs(28);
        assert_eq!(
            health.on_tick(t1, w1),
            TickDecision::Active {
                refresh_candidates: true,
                send_ping: true,
            }
        );
        assert_eq!(health.wake_probe_deadline, Some(t1 + WAKE_PROBE_TIMEOUT));

        // Server answers Ping (Event::Result) -> clears wake probe without reconnecting.
        health.on_result();
        assert_eq!(health.wake_probe_deadline, None);
    }

    #[test]
    fn frozen_monotonic_clock_still_pings_on_wall_heartbeat_and_expires_past_lease() {
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000);
        let mut health = ControlHealth::new(t0, w0);
        assert_eq!(
            health.on_tick(t0, w0),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );

        // Two consecutive 12s sleeps (< WAKE_WALL_JUMP) with frozen monotonic clock (1s each):
        let t1 = t0 + Duration::from_secs(1);
        let w1 = w0 + Duration::from_secs(12);
        assert_eq!(
            health.on_tick(t1, w1),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );
        assert_eq!(health.wake_probe_deadline, None);

        // Receiving Event::View right after wake resets last_wall and view freshness.
        let w2 = w1 + Duration::from_secs(2);
        health.on_view(w2);
        assert_eq!(
            health.on_tick(t1 + Duration::from_secs(1), w2),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: false,
            }
        );

        // Sleeping past LEASE (60s) with no View must reconnect immediately.
        assert_eq!(
            health.on_tick(t1 + Duration::from_secs(2), w2 + LEASE + Duration::from_secs(1)),
            TickDecision::Reconnect
        );
    }

    #[test]
    fn backwards_wall_clock_jump_falls_back_to_monotonic_heartbeat() {
        let t0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(3_000_000);
        let mut health = ControlHealth::new(t0, w0);
        assert_eq!(
            health.on_tick(t0, w0),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );

        // NTP step backwards by 5 minutes: no false wake, still pings when monotonic >= HEARTBEAT.
        let t1 = t0 + HEARTBEAT;
        let w_back = w0 - Duration::from_secs(300);
        assert_eq!(
            health.on_tick(t1, w_back),
            TickDecision::Active {
                refresh_candidates: false,
                send_ping: true,
            }
        );
        assert_eq!(health.wake_probe_deadline, None);
    }
}
