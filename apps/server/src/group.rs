use crate::store;
use axum::{
    extract::{ConnectInfo, FromRequestParts, ws::Utf8Bytes},
    http::request::Parts,
};
use fesen_acl::{MAX_ADDRESSES, count, union};
use fesen_proto::{
    Call, Code, DeviceOs, Event, MAX_CANDIDATES, MAX_DEVICES, MAX_IPV6_CANDIDATES,
    MAX_PUBLICATIONS, MemberSummary, Offering, Peer, Publication, View, candidate, candidate6,
};
use rusqlite::Connection;
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    net::{IpAddr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use url::Url;

const AUTH_WINDOW: Duration = Duration::from_secs(300);
const USER_FREE_ATTEMPTS: u32 = 5;
const IP_FREE_ATTEMPTS: u32 = 20;
const AUTH_BASE_LOCK: Duration = Duration::from_secs(60);
const AUTH_MAX_LOCK: Duration = Duration::from_secs(900);
const AUTH_MAX_ENTRIES: usize = 4096;

pub struct PeerIp(pub Option<IpAddr>);

impl<S: Send + Sync> FromRequestParts<S> for PeerIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0.ip()),
        ))
    }
}

struct FailRecord {
    failures: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
}

impl FailRecord {
    fn is_locked(&self, now: Instant) -> bool {
        self.locked_until.is_some_and(|until| until > now)
    }

    fn is_live(&self, now: Instant) -> bool {
        self.is_locked(now) || now.duration_since(self.window_start) <= AUTH_WINDOW
    }

    fn bump(&mut self, now: Instant, free_attempts: u32) {
        if !self.is_locked(now) && now.duration_since(self.window_start) > AUTH_WINDOW {
            self.failures = 0;
            self.window_start = now;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= free_attempts {
            let shift = (self.failures - free_attempts).min(4);
            let lock = AUTH_BASE_LOCK
                .saturating_mul(1u32 << shift)
                .min(AUTH_MAX_LOCK);
            self.locked_until = Some(now + lock);
        }
    }
}

#[derive(Default)]
struct AuthLimiter {
    by_user: HashMap<String, FailRecord>,
    by_ip: HashMap<IpAddr, FailRecord>,
}

impl AuthLimiter {
    fn check(&self, ip: Option<IpAddr>, user: &str) -> Result<(), Code> {
        let now = Instant::now();
        if self.by_user.get(user).is_some_and(|r| r.is_locked(now))
            || ip.is_some_and(|addr| self.by_ip.get(&addr).is_some_and(|r| r.is_locked(now)))
        {
            return Err(Code::Busy);
        }
        Ok(())
    }

    fn record_failure(&mut self, ip: Option<IpAddr>, user: &str) {
        let now = Instant::now();
        Self::bump_map(&mut self.by_user, user.to_owned(), now, USER_FREE_ATTEMPTS);
        if let Some(addr) = ip {
            Self::bump_map(&mut self.by_ip, addr, now, IP_FREE_ATTEMPTS);
        }
    }

    fn record_success(&mut self, _ip: Option<IpAddr>, user: &str) {
        self.by_user.remove(user);
    }

    fn bump_map<K: Eq + std::hash::Hash + Clone>(
        map: &mut HashMap<K, FailRecord>,
        key: K,
        now: Instant,
        free_attempts: u32,
    ) {
        if map.len() >= AUTH_MAX_ENTRIES && !map.contains_key(&key) {
            map.retain(|_, r| r.is_live(now));
            if map.len() >= AUTH_MAX_ENTRIES {
                let mut by_age: Vec<(Instant, K)> = map
                    .iter()
                    .map(|(k, r)| (r.window_start, k.clone()))
                    .collect();
                by_age.sort_unstable_by_key(|(ts, _)| *ts);
                let drop_count = by_age.len() / 2;
                for (_, old_key) in by_age.into_iter().take(drop_count.max(1)) {
                    map.remove(&old_key);
                }
            }
        }
        map.entry(key)
            .and_modify(|r| r.bump(now, free_attempts))
            .or_insert_with(|| {
                let mut r = FailRecord {
                    failures: 0,
                    window_start: now,
                    locked_until: None,
                };
                r.bump(now, free_attempts);
                r
            });
    }
}

#[derive(Clone)]
pub struct App {
    pub inner: Arc<Mutex<Group>>,
    auth_limiter: Arc<Mutex<AuthLimiter>>,
    view_gen: watch::Sender<u64>,
    pub password_slots: Arc<tokio::sync::Semaphore>,
    pub dummy_hash: Arc<String>,
    pub origin: Url,
    pub origin_header: Arc<str>,
    pub expected_authority: Arc<str>,
    pub join_link: Arc<str>,
    pub udp_port: u16,
    pub stun: Option<String>,
}

impl App {
    pub fn new(
        db: Connection,
        origin: Url,
        udp_port: u16,
        stun: Option<String>,
    ) -> Result<Self, Code> {
        let origin_header: Arc<str> = origin.origin().ascii_serialization().into();
        let expected_authority: Arc<str> = match (origin.host_str(), origin.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}").into(),
            (Some(host), None) => host.into(),
            _ => String::new().into(),
        };
        let mut link = Url::parse("fesen://join").unwrap();
        link.query_pairs_mut()
            .append_pair("server", origin.as_str());
        let join_link: Arc<str> = link.as_str().into();
        Ok(Self {
            inner: Arc::new(Mutex::new(Group {
                db,
                online: HashMap::new(),
                probes: HashMap::new(),
                probe_udp: udp_port != 0,
                view_gen: 0,
            })),
            auth_limiter: Arc::new(Mutex::new(AuthLimiter::default())),
            view_gen: watch::channel(0u64).0,
            password_slots: Arc::new(tokio::sync::Semaphore::new(3)),
            dummy_hash: Arc::new(store::password_hash(&store::secret())?),
            origin,
            origin_header,
            expected_authority,
            join_link,
            udp_port,
            stun,
        })
    }

    pub fn subscribe_views(&self) -> watch::Receiver<u64> {
        self.view_gen.subscribe()
    }

    pub fn changed(&self) {
        let rev = {
            let mut g = self.inner.lock().unwrap();
            g.view_gen = g.view_gen.wrapping_add(1);
            g.view_gen
        };
        self.view_gen.send_if_modified(|slot| {
            if rev > *slot {
                *slot = rev;
                true
            } else {
                false
            }
        });
    }

    pub async fn verify_limited(
        &self,
        ip: Option<IpAddr>,
        member: &str,
        password: String,
        admin: bool,
    ) -> Result<String, Code> {
        self.auth_limiter.lock().unwrap().check(ip, member)?;
        match self.verify(member, password, admin).await {
            Ok(hash) => {
                self.auth_limiter.lock().unwrap().record_success(ip, member);
                Ok(hash)
            }
            Err(Code::Unauthorized) => {
                self.auth_limiter.lock().unwrap().record_failure(ip, member);
                Err(Code::Unauthorized)
            }
            Err(other) => Err(other),
        }
    }

    async fn verify(&self, member: &str, password: String, admin: bool) -> Result<String, Code> {
        let hash = store::login_hash(&self.inner.lock().unwrap().db, member, admin);
        let permit = self
            .password_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Code::Busy)?;
        let test = hash
            .clone()
            .unwrap_or_else(|| self.dummy_hash.as_ref().clone());
        let ok = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            store::verify(&password, &test)
        })
        .await
        .map_err(|_| Code::Internal)?;
        hash.filter(|_| ok).ok_or(Code::Unauthorized)
    }

    pub async fn hash(&self, password: String) -> Result<String, Code> {
        let permit = self
            .password_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Code::Busy)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            store::password_hash(&password)
        })
        .await
        .map_err(|_| Code::Internal)?
    }
}

pub struct Group {
    pub db: Connection,
    pub online: HashMap<String, Device>,
    probes: HashMap<String, String>,
    probe_udp: bool,
    view_gen: u64,
}

pub const CLOSE_NORMAL: u8 = 0;
pub const CLOSE_REVOKED: u8 = 1;
pub const CLOSE_UNAUTHORIZED: u8 = 2;

pub struct Session {
    pub cancel: CancellationToken,
    pub close_reason: AtomicU8,
    pub probe: String,
    pub generation: u64,
}

pub struct Device {
    member: String,
    label: String,
    os: Option<DeviceOs>,
    machine_id: Option<String>,
    cert: Vec<u8>,
    local: Vec<SocketAddrV4>,
    ipv6: Vec<SocketAddrV6>,
    observed: Option<(SocketAddrV4, Instant)>,
    publications: Vec<Publication>,
    pub session: Arc<Session>,
    outgoing: mpsc::Sender<Utf8Bytes>,
}

impl Device {
    fn candidates(&self) -> Vec<SocketAddrV4> {
        let mut result = self.local.clone();
        // UDP probes run twice per heartbeat. A live control link alone does
        // not keep a previously observed NAT mapping valid.
        if let Some((observed, seen)) = self.observed
            && seen.elapsed() < fesen_proto::HEARTBEAT * 3
            && !result.contains(&observed)
        {
            result.push(observed);
        }
        result
    }
}

#[test]
fn expired_udp_observation_is_omitted_while_control_session_stays_online() {
    let app = App::new(
        Connection::open_in_memory().unwrap(),
        Url::parse("http://127.0.0.1:8080").unwrap(),
        4455,
        None,
    )
    .unwrap();
    let mut group = app.inner.lock().unwrap();
    let session = group
        .connect(ConnectDevice {
            id: "phone".into(),
            member: "member".into(),
            label: "Phone".into(),
            os: Some(DeviceOs::Android),
            machine_id: None,
            cert: vec![1],
            outgoing: mpsc::channel(1).0,
        })
        .unwrap();
    let addr = "192.0.2.9:4567".parse().unwrap();
    group.observe(&session.probe, addr);
    let device = group.online.get_mut("phone").unwrap();
    assert_eq!(device.candidates(), vec![addr]);
    device.observed.as_mut().unwrap().1 -= fesen_proto::HEARTBEAT * 3;
    assert!(device.candidates().is_empty());
    assert!(group.current("phone", &session));
}

pub struct ConnectDevice {
    pub id: String,
    pub member: String,
    pub label: String,
    pub os: Option<DeviceOs>,
    pub machine_id: Option<String>,
    pub cert: Vec<u8>,
    pub outgoing: mpsc::Sender<Utf8Bytes>,
}

impl Group {
    pub fn connect(&mut self, dev: ConnectDevice) -> Result<Arc<Session>, Code> {
        if self.online.len() >= MAX_DEVICES && !self.online.contains_key(&dev.id) {
            return Err(Code::Limit);
        }
        self.remove(&dev.id, false);
        // The device certificate is stable across reconnects, so the session
        // generation is the signal peers use to discard cached QUIC paths.
        let generation = rand::random::<u64>().max(1);
        let session = Arc::new(Session {
            cancel: CancellationToken::new(),
            close_reason: AtomicU8::new(CLOSE_NORMAL),
            probe: if self.probe_udp {
                store::secret()
            } else {
                String::new()
            },
            generation,
        });
        if self.probe_udp {
            self.probes.insert(session.probe.clone(), dev.id.clone());
        }
        self.online.insert(
            dev.id,
            Device {
                member: dev.member,
                label: dev.label,
                os: dev.os,
                machine_id: dev.machine_id,
                cert: dev.cert,
                outgoing: dev.outgoing,
                session: session.clone(),
                local: vec![],
                ipv6: vec![],
                observed: None,
                publications: vec![],
            },
        );
        Ok(session)
    }

    pub fn remove(&mut self, id: &str, revoked: bool) {
        self.remove_with_reason(id, if revoked { CLOSE_REVOKED } else { CLOSE_NORMAL });
    }

    pub fn remove_with_reason(&mut self, id: &str, reason: u8) {
        if let Some(entry) = self.online.remove(id) {
            self.probes.remove(&entry.session.probe);
            if reason != CLOSE_NORMAL {
                entry.session.close_reason.store(reason, Ordering::Release);
            }
            entry.session.cancel.cancel();
        }
    }

    pub fn remove_member(&mut self, member: &str) {
        let ids: Vec<_> = self
            .online
            .iter()
            .filter(|(_, device)| device.member == member)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.remove_with_reason(&id, CLOSE_UNAUTHORIZED);
        }
    }

    pub fn current(&self, id: &str, session: &Arc<Session>) -> bool {
        self.online
            .get(id)
            .is_some_and(|d| Arc::ptr_eq(&d.session, session))
    }

    pub fn observe(&mut self, probe: &str, addr: SocketAddrV4) {
        if !addr.ip().is_unspecified()
            && !addr.ip().is_multicast()
            && addr.port() != 0
            && let Some(device) = self
                .probes
                .get(probe)
                .and_then(|id| self.online.get_mut(id))
        {
            device.observed = Some((addr, Instant::now()));
        }
    }

    pub fn services(&self) -> Vec<Offering> {
        let cap: usize = self.online.values().map(|d| d.publications.len()).sum();
        let mut services = Vec::with_capacity(cap);
        for (id, d) in &self.online {
            services.extend(d.publications.iter().map(|s| Offering {
                owner: id.clone(),
                member: d.member.clone(),
                device: Some(d.label.clone()),
                device_os: d.os,
                service: s.clone(),
            }));
        }
        services.sort_unstable_by(|a, b| {
            (&a.member, &a.device, &a.service.name, &a.service.id).cmp(&(
                &b.member,
                &b.device,
                &b.service.name,
                &b.service.id,
            ))
        });
        services
    }

    pub fn view_for(&self, viewer_id: &str, viewer_member: &str) -> (u64, View) {
        let viewer_online = self.online.get(viewer_id);
        let mut peers = Vec::new();
        let mut services = Vec::new();
        let mut online_members = HashSet::with_capacity(self.online.len());
        for (peer_id, d) in &self.online {
            online_members.insert(d.member.as_str());
            let mut can_view_any = false;
            for s in &d.publications {
                if s.scope.allows(&d.member, viewer_member) {
                    can_view_any = true;
                    let mut service = s.clone();
                    service.scope = s.scope.redacted_for(&d.member, viewer_member);
                    services.push(Offering {
                        owner: peer_id.clone(),
                        member: d.member.clone(),
                        device: Some(d.label.clone()),
                        device_os: d.os,
                        service,
                    });
                }
            }
            let can_connect_to_viewer = viewer_online.is_some_and(|me| {
                me.publications
                    .iter()
                    .any(|p| p.scope.allows(viewer_member, &d.member))
            });
            if peer_id == viewer_id
                || d.member == viewer_member
                || can_view_any
                || can_connect_to_viewer
            {
                peers.push(Peer {
                    id: peer_id.clone(),
                    member: d.member.clone(),
                    certificate: d.cert.clone(),
                    generation: d.session.generation,
                });
            }
        }
        peers.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        services.sort_unstable_by(|a, b| {
            (&a.member, &a.device, &a.service.name, &a.service.id).cmp(&(
                &b.member,
                &b.device,
                &b.service.name,
                &b.service.id,
            ))
        });
        let members = store::enabled_members(&self.db)
            .into_iter()
            .map(|name| {
                let online = online_members.contains(name.as_str());
                MemberSummary { name, online }
            })
            .collect();
        (
            self.view_gen,
            View {
                peers,
                services,
                members,
            },
        )
    }

    pub fn call(&mut self, id: &str, session: &Arc<Session>, call: Call) -> Result<bool, Code> {
        if !self.current(id, session) {
            return Err(Code::Unauthorized);
        }
        match call {
            Call::Publish { mut service } => {
                let member = self.online[id].member.clone();
                service.scope = service.scope.checked_for_owner(&member)?;
                let service = service.checked()?;
                let mut pool = Vec::new();
                let mut publications = 0;
                let mut replace_idx = None;
                for (other_id, other) in &self.online {
                    for (idx, existing) in other.publications.iter().enumerate() {
                        if existing.id == service.id {
                            if other_id != id {
                                return Err(Code::Conflict);
                            }
                            if existing == &service {
                                return Ok(false);
                            }
                            replace_idx = Some(idx);
                            continue;
                        }
                        if other_id == id && existing.rules.conflicts(&service.rules) {
                            return Err(Code::Conflict);
                        }
                        publications += 1;
                        pool.extend(
                            existing
                                .rules
                                .ips
                                .iter()
                                .map(|r| (u32::from(r.start), u32::from(r.end))),
                        );
                    }
                }
                pool.extend(
                    service
                        .rules
                        .ips
                        .iter()
                        .map(|r| (u32::from(r.start), u32::from(r.end))),
                );
                let mine = &mut self.online.get_mut(id).unwrap().publications;
                if replace_idx.is_none() && (mine.len() >= 32 || publications >= MAX_PUBLICATIONS) {
                    return Err(Code::Limit);
                }
                if count(&union(pool)) > MAX_ADDRESSES {
                    return Err(Code::Limit);
                }
                if let Some(idx) = replace_idx {
                    mine[idx] = service;
                } else {
                    mine.push(service);
                }
                Ok(true)
            }
            Call::Unpublish { id: publication } => {
                let mine = &mut self.online.get_mut(id).unwrap().publications;
                let before = mine.len();
                mine.retain(|p| p.id != publication);
                Ok(mine.len() != before)
            }
            Call::Candidates {
                mut local,
                extra,
                mut ipv6,
            } => {
                if local.len() + extra.len() > MAX_CANDIDATES
                    || ipv6.len() > MAX_IPV6_CANDIDATES
                    || ipv6.iter().any(|&a| !candidate6(a))
                    || local.iter().any(|a| {
                        let ip = a.ip();
                        !(ip.is_private() || ip.is_link_local()) || a.port() == 0
                    })
                    || extra.iter().any(|&a| !candidate(a))
                {
                    return Err(Code::Invalid);
                }
                local.extend(extra);
                local.sort_unstable();
                local.dedup();
                ipv6.sort_unstable();
                ipv6.dedup();
                let device = self.online.get_mut(id).unwrap();
                device.local = local;
                device.ipv6 = ipv6;
                Ok(false)
            }
            Call::Punch { peer } => {
                if peer == id {
                    return Err(Code::Invalid);
                }
                let b = self.online.get(&peer).ok_or(Code::Offline)?;
                let a = &self.online[id];
                if !b
                    .publications
                    .iter()
                    .any(|p| p.scope.allows(&b.member, &a.member))
                {
                    return Err(Code::Unauthorized);
                }
                let to_b = serde_json::to_string(&Event::Punch {
                    peer: id.to_owned(),
                    generation: Some(a.session.generation),
                    candidates: a.candidates(),
                    ipv6: a.ipv6.clone(),
                })
                .map_err(|_| Code::Internal)?;
                let to_a = serde_json::to_string(&Event::Punch {
                    peer,
                    generation: Some(b.session.generation),
                    candidates: b.candidates(),
                    ipv6: b.ipv6.clone(),
                })
                .map_err(|_| Code::Internal)?;
                b.outgoing
                    .try_send(Utf8Bytes::from(to_b))
                    .map_err(|_| Code::Busy)?;
                a.outgoing
                    .try_send(Utf8Bytes::from(to_a))
                    .map_err(|_| Code::Busy)?;
                Ok(false)
            }
            Call::Ping => {
                store::refresh_admin_device_token(&self.db, id);
                Ok(false)
            }
            Call::Logout => {
                self.db
                    .execute("UPDATE devices SET token=NULL WHERE id=?1", [id])
                    .map_err(|_| Code::Internal)?;
                store::delete_admin_device_tokens(&self.db, id);
                self.remove(id, false);
                Ok(true)
            }
            Call::RenameDevice { label } => {
                let label = store::rename_device(&self.db, id, &label)?;
                let device = self.online.get_mut(id).unwrap();
                if device.label == label {
                    return Ok(false);
                }
                device.label = label;
                Ok(true)
            }
            Call::SavePref { pref } => {
                let member = self.online[id].member.clone();
                store::save_pref(&self.db, &member, &pref)?;
                self.sync_member(&member);
                Ok(false)
            }
            Call::SaveProfile { profile } => {
                let member = self.online[id].member.clone();
                store::save_profile(&self.db, &member, &profile)?;
                self.sync_member(&member);
                Ok(false)
            }
            Call::DeleteProfile { machine_id } => {
                let member = self.online[id].member.clone();
                store::delete_profile(&self.db, &member, &machine_id)?;
                self.sync_member(&member);
                Ok(false)
            }
        }
    }

    pub fn sync_member(&self, member: &str) {
        let Ok(prefs) = store::list_prefs(&self.db, member) else {
            return;
        };
        let Ok(profiles) = store::list_profiles(&self.db, member) else {
            return;
        };
        for d in self.online.values().filter(|d| d.member == member) {
            let scoped = Self::scope_profiles(&profiles, d.machine_id.as_deref());
            if let Ok(json) = serde_json::to_string(&Event::Sync {
                prefs: prefs.clone(),
                profiles: scoped,
            }) {
                let _ = d.outgoing.try_send(Utf8Bytes::from(json));
            }
        }
    }

    pub fn scope_profiles(
        profiles: &[fesen_proto::DeviceProfile],
        machine_id: Option<&str>,
    ) -> Vec<fesen_proto::DeviceProfile> {
        profiles
            .iter()
            .cloned()
            .map(|mut p| {
                if machine_id != Some(p.machine_id.as_str()) {
                    p.forwards.clear();
                }
                p
            })
            .collect()
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use fesen_acl::Rules;
    use fesen_proto::ShareScope;

    fn make_pub(id: &str, name: &str, ip: &str, port: &str, scope: ShareScope) -> Publication {
        Publication {
            id: id.into(),
            name: name.into(),
            rules: Rules::parse(ip, port).unwrap(),
            follow_local: false,
            http: false,
            kind: None,
            host_os: None,
            scope,
        }
    }

    fn add_device(
        group: &mut Group,
        id: &str,
        member: &str,
        label: &str,
    ) -> (Arc<Session>, mpsc::Receiver<Utf8Bytes>) {
        let (tx, rx) = mpsc::channel(4);
        let session = group
            .connect(ConnectDevice {
                id: id.into(),
                member: member.into(),
                label: label.into(),
                os: Some(DeviceOs::Linux),
                machine_id: None,
                cert: vec![id.as_bytes()[0]],
                outgoing: tx,
            })
            .unwrap();
        (session, rx)
    }

    fn setup_db_and_app() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let db = store::db(&dir.path().join("db")).unwrap();
        let app = App::new(db, Url::parse("http://127.0.0.1:8080").unwrap(), 0, None).unwrap();
        (dir, app)
    }

    #[test]
    fn self_only_scope_isolates_service_peers_and_punch() {
        let (_dir, app) = setup_db_and_app();
        let mut g = app.inner.lock().unwrap();
        let (alice1, _rx_a1) = add_device(&mut g, "alice-1", "alice", "AliceMac");
        let (alice2, _rx_a2) = add_device(&mut g, "alice-2", "alice", "AlicePhone");
        let (bob, _rx_b) = add_device(&mut g, "bob-1", "bob", "BobPC");

        let svc_id = "00000000000000000000000000000001";
        let changed = g
            .call(
                "alice-1",
                &alice1,
                Call::Publish {
                    service: make_pub(
                        svc_id,
                        "Private",
                        "192.0.2.10",
                        "8080",
                        ShareScope::SelfOnly,
                    ),
                },
            )
            .unwrap();
        assert!(changed);

        // Publisher's own second device sees the service and alice-1 peer.
        let (_, alice2_view) = g.view_for("alice-2", "alice");
        assert_eq!(alice2_view.services.len(), 1);
        assert_eq!(alice2_view.services[0].service.id, svc_id);
        assert_eq!(alice2_view.services[0].service.scope, ShareScope::SelfOnly);
        assert!(
            alice2_view
                .peers
                .iter()
                .any(|p| p.id == "alice-1" && p.member == "alice")
        );

        // Bob cannot see the service, does not receive alice-1's peer cert, and cannot punch.
        let (_, bob_view) = g.view_for("bob-1", "bob");
        assert!(bob_view.services.is_empty());
        assert_eq!(
            bob_view
                .peers
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["bob-1"]
        );
        assert_eq!(
            g.call(
                "bob-1",
                &bob,
                Call::Punch {
                    peer: "alice-1".into(),
                },
            ),
            Err(Code::Unauthorized)
        );
        // Same-member device CAN punch.
        assert_eq!(
            g.call(
                "alice-2",
                &alice2,
                Call::Punch {
                    peer: "alice-1".into(),
                },
            ),
            Ok(false)
        );
    }

    #[test]
    fn members_scope_redacts_recipients_and_blocks_excluded_members() {
        let (_dir, app) = setup_db_and_app();
        let mut g = app.inner.lock().unwrap();
        let (alice1, _rx_a1) = add_device(&mut g, "alice-1", "alice", "AliceMac");
        let (_alice2, _rx_a2) = add_device(&mut g, "alice-2", "alice", "AlicePhone");
        let (bob, _rx_b) = add_device(&mut g, "bob-1", "bob", "BobPC");
        let (_carol, _rx_c) = add_device(&mut g, "carol-1", "carol", "CarolPC");
        let (dave, _rx_d) = add_device(&mut g, "dave-1", "dave", "DavePC");

        let svc_id = "00000000000000000000000000000002";
        g.call(
            "alice-1",
            &alice1,
            Call::Publish {
                service: make_pub(
                    svc_id,
                    "TeamOnly",
                    "192.0.2.20",
                    "443",
                    ShareScope::Members {
                        members: vec!["carol".into(), "alice".into(), "bob".into()],
                    },
                ),
            },
        )
        .unwrap();

        // Publisher's own second device and admin services() see full list (owner removed by checked_for_owner).
        let expected_full = ShareScope::Members {
            members: vec!["bob".into(), "carol".into()],
        };
        let (_, alice2_view) = g.view_for("alice-2", "alice");
        assert_eq!(alice2_view.services[0].service.scope, expected_full);
        assert_eq!(g.services()[0].service.scope, expected_full);

        // Included member bob sees the service redacted to only himself, plus alice-1 in peers.
        let (_, bob_view) = g.view_for("bob-1", "bob");
        assert_eq!(bob_view.services.len(), 1);
        assert_eq!(
            bob_view.services[0].service.scope,
            ShareScope::Members {
                members: vec!["bob".into()],
            }
        );
        assert!(bob_view.peers.iter().any(|p| p.id == "alice-1"));
        assert!(!bob_view.peers.iter().any(|p| p.id == "carol-1"));
        assert_eq!(
            g.call(
                "bob-1",
                &bob,
                Call::Punch {
                    peer: "alice-1".into(),
                },
            ),
            Ok(false)
        );

        // Publisher sees bob-1 and carol-1 in peers (reverse direction) but not dave-1.
        let (_, alice1_view) = g.view_for("alice-1", "alice");
        let peer_ids: Vec<_> = alice1_view.peers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(peer_ids, vec!["alice-1", "alice-2", "bob-1", "carol-1"]);

        // Excluded member dave sees nothing and cannot punch.
        let (_, dave_view) = g.view_for("dave-1", "dave");
        assert!(dave_view.services.is_empty());
        assert_eq!(
            dave_view
                .peers
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["dave-1"]
        );
        assert_eq!(
            g.call(
                "dave-1",
                &dave,
                Call::Punch {
                    peer: "alice-1".into(),
                },
            ),
            Err(Code::Unauthorized)
        );

        // Members scope containing only owner is rejected.
        assert_eq!(
            g.call(
                "alice-1",
                &alice1,
                Call::Publish {
                    service: make_pub(
                        "00000000000000000000000000000009",
                        "Bad",
                        "192.0.2.21",
                        "443",
                        ShareScope::Members {
                            members: vec!["alice".into()],
                        },
                    ),
                },
            ),
            Err(Code::Invalid)
        );
    }

    #[test]
    fn mixed_services_on_one_device_expose_only_allowed_service() {
        let (_dir, app) = setup_db_and_app();
        let mut g = app.inner.lock().unwrap();
        let (alice, _rx_a) = add_device(&mut g, "alice-1", "alice", "AliceMac");
        let (bob, _rx_b) = add_device(&mut g, "bob-1", "bob", "BobPC");

        let group_id = "00000000000000000000000000000003";
        let self_id = "00000000000000000000000000000004";
        g.call(
            "alice-1",
            &alice,
            Call::Publish {
                service: make_pub(group_id, "Shared", "192.0.2.30", "80", ShareScope::Group),
            },
        )
        .unwrap();
        g.call(
            "alice-1",
            &alice,
            Call::Publish {
                service: make_pub(self_id, "Secret", "192.0.2.30", "22", ShareScope::SelfOnly),
            },
        )
        .unwrap();

        let (_, bob_view) = g.view_for("bob-1", "bob");
        assert_eq!(bob_view.services.len(), 1);
        assert_eq!(bob_view.services[0].service.id, group_id);
        assert!(
            bob_view
                .peers
                .iter()
                .any(|p| p.id == "alice-1" && p.member == "alice")
        );
        assert_eq!(
            g.call(
                "bob-1",
                &bob,
                Call::Punch {
                    peer: "alice-1".into(),
                },
            ),
            Ok(false)
        );
    }

    #[test]
    fn live_publish_updates_scope_atomically_in_place() {
        let (_dir, app) = setup_db_and_app();
        let mut g = app.inner.lock().unwrap();
        let (alice, _rx_a) = add_device(&mut g, "alice-1", "alice", "AliceMac");
        let (bob, _rx_b) = add_device(&mut g, "bob-1", "bob", "BobPC");

        let svc_id = "00000000000000000000000000000005";
        let other_id = "00000000000000000000000000000006";
        g.call(
            "alice-1",
            &alice,
            Call::Publish {
                service: make_pub(svc_id, "App", "192.0.2.40", "80", ShareScope::Group),
            },
        )
        .unwrap();
        g.call(
            "alice-1",
            &alice,
            Call::Publish {
                service: make_pub(other_id, "Other", "192.0.2.41", "80", ShareScope::SelfOnly),
            },
        )
        .unwrap();

        // Identical republish is a no-op.
        assert_eq!(
            g.call(
                "alice-1",
                &alice,
                Call::Publish {
                    service: make_pub(svc_id, "App", "192.0.2.40", "80", ShareScope::Group),
                },
            ),
            Ok(false)
        );

        let (_, bob_before) = g.view_for("bob-1", "bob");
        assert_eq!(bob_before.services.len(), 1);
        assert!(bob_before.peers.iter().any(|p| p.id == "alice-1"));

        // Conflicting rule with another service on same device fails without mutating existing publication.
        assert_eq!(
            g.call(
                "alice-1",
                &alice,
                Call::Publish {
                    service: make_pub(svc_id, "App", "192.0.2.41", "80", ShareScope::SelfOnly),
                },
            ),
            Err(Code::Conflict)
        );
        assert_eq!(g.view_for("bob-1", "bob").1.services.len(), 1);

        // Changing scope from Group -> SelfOnly updates in-place and immediately hides service & peer from bob.
        assert_eq!(
            g.call(
                "alice-1",
                &alice,
                Call::Publish {
                    service: make_pub(svc_id, "App", "192.0.2.40", "80", ShareScope::SelfOnly),
                },
            ),
            Ok(true)
        );
        let (_, bob_after) = g.view_for("bob-1", "bob");
        assert!(bob_after.services.is_empty());
        assert!(!bob_after.peers.iter().any(|p| p.id == "alice-1"));
        assert_eq!(
            g.call(
                "bob-1",
                &bob,
                Call::Punch {
                    peer: "alice-1".into(),
                },
            ),
            Err(Code::Unauthorized)
        );

        // Another device cannot hijack svc_id via in-place update.
        assert_eq!(
            g.call(
                "bob-1",
                &bob,
                Call::Publish {
                    service: make_pub(svc_id, "Hijack", "192.0.2.42", "80", ShareScope::Group),
                },
            ),
            Err(Code::Conflict)
        );
    }

    #[test]
    fn view_members_lists_enabled_members_with_online_status() {
        let (_dir, app) = setup_db_and_app();
        let mut g = app.inner.lock().unwrap();
        let hash = "unused-hash";
        store::create(&g.db, "carol", hash, false).unwrap();
        store::create(&g.db, "alice", hash, false).unwrap();
        store::create(&g.db, "bob", hash, false).unwrap();
        store::create(&g.db, "disabled_user", hash, false).unwrap();
        store::change_user(&mut g.db, "disabled_user", None, Some(true)).unwrap();

        let _a = add_device(&mut g, "alice-1", "alice", "AliceMac");
        let _d = add_device(&mut g, "disabled-1", "disabled_user", "DisabledPC");

        let (_, view) = g.view_for("alice-1", "alice");
        assert_eq!(
            view.members,
            vec![
                MemberSummary {
                    name: "alice".into(),
                    online: true,
                },
                MemberSummary {
                    name: "bob".into(),
                    online: false,
                },
                MemberSummary {
                    name: "carol".into(),
                    online: false,
                },
            ]
        );
    }
}
