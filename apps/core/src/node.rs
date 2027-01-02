mod commands;
mod forwards;
mod shares;
#[cfg(test)]
mod tests;
mod tunnel;
mod types;

pub use types::{Command, HostServiceInput, Status};

use crate::{
    control::{Link, Session},
    local::{Identity, Local, Log, Login, private_dir},
    packets,
    platform::{DeviceInfo, Network, Platform, Tun},
    routing::Routes,
    traffic::TrafficTracker,
};
use fesen_proto::{Code, Credential, LocalForwardStatus, origin};
use std::{
    collections::{HashMap, HashSet},
    io,
    net::Ipv4Addr,
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use types::{ForwardHandle, ForwardKey, State};

pub(super) const UI_LEASE: Duration = Duration::from_secs(60);

pub struct Core {
    dir: PathBuf,
    device_info: DeviceInfo,
    state: Mutex<State>,
    pub(crate) platform: Arc<dyn Platform>,
    pub(crate) log: Arc<Log>,
    operations: Arc<tokio::sync::Mutex<()>>,
    forwards_lock: tokio::sync::Mutex<HashMap<ForwardKey, ForwardHandle>>,
    host_probe_lock: tokio::sync::Mutex<()>,
    probe_cancel: Mutex<Option<CancellationToken>>,
    network_probe: tokio::sync::Mutex<Instant>,
    network_epoch: watch::Sender<()>,
    reconnect: Notify,
    pub(super) monitor_wake: Notify,
    pub(crate) routes: RwLock<Routes>,
    changes: watch::Sender<u64>,
    status_seq: AtomicU64,
    pub(crate) quit: CancellationToken,
    applied_shutdown: CancellationToken,
    forwards_shutdown: CancellationToken,
    pub(crate) traffic: Arc<TrafficTracker>,
    keep_access: bool,
}

impl Core {
    pub fn new(
        dir: PathBuf,
        platform: Arc<dyn Platform>,
        keep_access: bool,
    ) -> io::Result<Arc<Self>> {
        private_dir(&dir)?;
        let local = Local::load(&dir)?;
        let device_info = platform.device_info();
        let network = platform.network().unwrap_or_default();
        let log = Arc::new(Log::new(&dir));
        log.prune();
        let traffic = Arc::new(TrafficTracker::new(log.clone()));
        // A GUI can outlive its core. Do not reuse either its conditional poll
        // tag or its cached probe generation. Leave room for the two tag bits
        // and subsequent increments inside JavaScript's exact integer range.
        let generation = (rand::random::<u64>() >> 16) + 1;
        let core = Arc::new(Self {
            dir,
            device_info,
            platform,
            log,
            state: Mutex::new(State {
                local,
                network,
                network_generation: generation,
                link: None,
                view: vec![],
                members: vec![],
                peer_names: HashMap::new(),
                latest: HashSet::new(),
                sharing: HashMap::new(),
                forward_states: HashMap::new(),
                cloud_profiles: vec![],
                profile_synced: false,
                dismissed_restore: false,
                wanted: false,
                restore_pending: false,
                auto_share_blocked: false,
                ui_until: Some(Instant::now() + UI_LEASE),
                error: None,
                is_admin: false,
                admin_token: None,
            }),
            operations: Arc::new(tokio::sync::Mutex::new(())),
            forwards_lock: tokio::sync::Mutex::new(HashMap::new()),
            host_probe_lock: tokio::sync::Mutex::new(()),
            probe_cancel: Mutex::new(None),
            network_probe: tokio::sync::Mutex::new(Instant::now() - Duration::from_secs(1)),
            network_epoch: watch::channel(()).0,
            reconnect: Notify::new(),
            monitor_wake: Notify::new(),
            routes: RwLock::new(Routes::default()),
            changes: watch::channel(0).0,
            status_seq: AtomicU64::new(generation),
            quit: CancellationToken::new(),
            applied_shutdown: CancellationToken::new(),
            forwards_shutdown: CancellationToken::new(),
            traffic,
            keep_access,
        });
        if core.platform.system_routing() {
            packets::spawn(core.clone())?;
            tokio::spawn(core.clone().route_worker());
        } else {
            core.applied_shutdown.cancel();
        }
        tokio::spawn(core.clone().forward_worker());
        tokio::spawn(core.clone().monitor());
        Ok(core)
    }

    pub fn network(&self) -> Network {
        self.state.lock().unwrap().network.clone()
    }

    pub(crate) fn dns_servers(&self) -> Vec<Ipv4Addr> {
        self.state.lock().unwrap().network.dns.clone()
    }

    #[cfg(target_os = "android")]
    pub(crate) fn running(&self) -> bool {
        self.state.lock().unwrap().wanted
    }

    pub(crate) fn is_sharing(&self) -> bool {
        !self.state.lock().unwrap().sharing.is_empty()
    }

    fn network_known(&self) -> bool {
        self.state.lock().unwrap().network.known()
    }

    fn has_work(&self, state: &State) -> bool {
        !state.sharing.is_empty()
            || self.traffic.active_count() != 0
            || (self.keep_access && state.wanted)
            || (state.wanted && !state.local.forwards().is_empty())
    }

    #[cfg(windows)]
    pub(crate) fn visual_state(&self) -> u8 {
        let state = self.state.lock().unwrap();
        let online = self.platform.access_ready()
            && state
                .link
                .as_ref()
                .is_some_and(|l| l.direct.membership.is_fresh());
        if online {
            2
        } else if state.wanted {
            1
        } else {
            0
        }
    }

    #[cfg(windows)]
    pub(crate) fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn bump_status(&self) {
        self.status_seq.fetch_add(1, Ordering::Release);
    }

    fn status_tag(&self, state: &State) -> (u64, bool, bool) {
        let seq = self.status_seq.load(Ordering::Acquire);
        let online = self.platform.access_ready()
            && state
                .link
                .as_ref()
                .is_some_and(|l| l.direct.membership.is_fresh());
        let background = self.has_work(state);
        let tag = (seq << 2) | (u64::from(online) << 1) | u64::from(background);
        (tag, online, background)
    }

    pub(super) fn touch_ui(&self) {
        let mut state = self.state.lock().unwrap();
        if state.ui_until.is_some() {
            state.ui_until = Some(Instant::now() + UI_LEASE);
        }
    }

    pub(crate) fn poll_status(&self, ui: bool, since: u64) -> Result<Option<Status>, Code> {
        if self.quit.is_cancelled() {
            return Err(Code::NotConnected);
        }
        let mut state = self.state.lock().unwrap();
        if ui && state.ui_until.is_some() {
            state.ui_until = Some(Instant::now() + UI_LEASE);
        }
        let (tag, online, background) = self.status_tag(&state);
        if since != 0 && since == tag {
            return Ok(None);
        }
        Ok(Some(self.build_status(&state, tag, online, background)))
    }

    fn device_name(&self, local: &Local) -> String {
        local
            .device_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.device_info.name.clone())
    }

    pub fn status(&self) -> Status {
        let state = self.state.lock().unwrap();
        let (tag, online, background) = self.status_tag(&state);
        self.build_status(&state, tag, online, background)
    }

    fn build_status(&self, state: &State, version: u64, online: bool, background: bool) -> Status {
        let routes = self.routes.read().unwrap();
        let mut active: Vec<_> = state.sharing.keys().cloned().collect();
        active.sort_unstable();
        let mut forwards: Vec<_> = state
            .local
            .forwards()
            .iter()
            .map(|m| {
                state
                    .forward_states
                    .get(&(m.service.clone(), m.target_ip, m.target_port))
                    .cloned()
                    .unwrap_or(LocalForwardStatus {
                        service: m.service.clone(),
                        target_ip: m.target_ip,
                        target_port: m.target_port,
                        local_port: m.local_port,
                        active: false,
                        error: None,
                        suggested_port: None,
                    })
            })
            .collect();
        forwards.sort_unstable_by(|a, b| {
            (&a.service, a.target_ip, a.target_port, a.local_port).cmp(&(
                &b.service,
                b.target_ip,
                b.target_port,
                b.local_port,
            ))
        });
        let restore_prompt = if state.local.session.is_some()
            && state.local.shares().is_empty()
            && state.local.forwards().is_empty()
            && !state.dismissed_restore
        {
            state
                .cloud_profiles
                .iter()
                .find(|p| {
                    p.machine_id == self.device_info.machine_id
                        && (!p.shares.is_empty() || !p.forwards.is_empty())
                })
                .cloned()
        } else {
            None
        };
        Status {
            version,
            network_generation: state.network_generation,
            server: state.local.server.clone(),
            member: state.local.session.as_ref().map(|s| s.member.clone()),
            device_id: state.link.as_ref().map(|l| l.id.clone()),
            local_ipv4: state.network.unique_local_ipv4(),
            machine_id: self.device_info.machine_id.clone(),
            device_os: self.device_info.os,
            device_name: self.device_name(&state.local),
            online,
            running: state.wanted,
            background,
            system_routing: self.platform.system_routing(),
            routes_ready: routes.ready_for(&state.view),
            is_admin: state.is_admin,
            admin_ready: state.admin_token.is_some(),
            services: state.view.clone(),
            members: state.members.clone(),
            shares: state.local.shares().to_vec(),
            active,
            active_flows: self.traffic.active_count(),
            labels: state.local.labels().to_vec(),
            virtual_ips: routes.mappings.clone(),
            service_virtual_ips: routes.service_mappings.clone(),
            aliases: routes.aliases.clone(),
            forwards,
            cloud_profiles: state.cloud_profiles.clone(),
            restore_prompt,
            error: state.error,
            auto_connect: state.local.auto_connect,
            auto_share: state.local.auto_share,
            cloud_backup: state.local.cloud_backup(),
            default_scope: state.local.default_scope(),
            auto_share_blocked: state.auto_share_blocked,
            suggested_port: None,
            http_status: None,
            probe: None,
            host_probe: None,
            admin_data: None,
            logs: None,
            verbose_logs: self.log.is_verbose(),
            traffic: None,
        }
    }

    pub fn report(&self, error: Code) {
        let new = {
            let mut state = self.state.lock().unwrap();
            // A flow cancelled by the network change must not hide why sharing stopped.
            if state.error == Some(Code::NetworkChanged)
                && matches!(
                    error,
                    Code::Offline
                        | Code::NotConnected
                        | Code::DirectFailed
                        | Code::TargetTimeout
                        | Code::TargetUnavailable
                        | Code::Busy
                        | Code::HttpInvalid
                        | Code::ProtocolMismatch
                        | Code::Unauthorized
                )
            {
                return;
            }
            let new = state.error != Some(error);
            state.error = Some(error);
            new
        };
        if new {
            self.bump_status();
            self.log.event(error);
        }
    }

    pub(super) fn clear_flow_error(&self) {
        let cleared = {
            let mut state = self.state.lock().unwrap();
            if matches!(
                state.error,
                Some(
                    Code::Offline
                        | Code::DirectFailed
                        | Code::TargetTimeout
                        | Code::TargetUnavailable
                        | Code::Busy
                        | Code::HttpInvalid
                        | Code::ProtocolMismatch
                )
            ) {
                state.error = None;
                true
            } else {
                false
            }
        };
        if cleared {
            self.bump_status();
        }
    }

    fn changed(&self) {
        self.bump_status();
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn notify_access_changed(&self) {
        self.changed();
    }

    fn edit(&self, change: impl FnOnce(&mut Local) -> Result<(), Code>) -> Result<(), Code> {
        let mut state = self.state.lock().unwrap();
        let mut next = state.local.clone();
        change(&mut next)?;
        next.save(&self.dir)?;
        state.local = next;
        self.bump_status();
        Ok(())
    }

    async fn resume(self: &Arc<Self>) -> Result<(), Code> {
        let session = {
            let state = self.state.lock().unwrap();
            if state.link.is_some() {
                return Ok(());
            }
            state.local.session.clone().ok_or(Code::Unauthorized)?
        };
        let Err(error) = self
            .connect(
                Credential::Resume {
                    token: session.token,
                },
                &session.member,
            )
            .await
        else {
            return Ok(());
        };
        // A cold start can race DHCP/DNS or an underlay change. Keep the
        // monitor alive even if we have never completed a handshake.
        let transient = matches!(error, Code::NotConnected | Code::NetworkChanged);
        {
            let mut state = self.state.lock().unwrap();
            state.restore_pending = false;
            if transient && !self.quit.is_cancelled() && !state.wanted {
                state.wanted = true;
                self.changed();
            }
        }
        if transient {
            // sample_network reports a sticky NetworkChanged separately when
            // it actually interrupted sharing, not just a pending handshake.
            return Err(Code::NotConnected);
        }
        self.disconnect(false);
        if matches!(error, Code::Unauthorized | Code::DeviceRevoked) {
            self.edit(|l| {
                l.session = None;
                if error == Code::DeviceRevoked {
                    l.identities.remove(&session.member);
                }
                Ok(())
            })?;
        }
        Err(error)
    }

    async fn connect(self: &Arc<Self>, credential: Credential, member: &str) -> Result<(), Code> {
        let started = Instant::now();
        let (address, existing_identity, mut network_changed) = {
            let s = self.state.lock().unwrap();
            (
                origin(&s.local.server)?,
                s.local.identities.get(member).cloned(),
                self.network_epoch.subscribe(),
            )
        };
        let had_existing = existing_identity.is_some();
        let mut identity = existing_identity.map_or_else(Identity::new, Ok)?;
        let session = match tokio::select! {
            _ = self.quit.cancelled() => return Err(Code::NotConnected),
            _ = network_changed.changed() => return Err(Code::NetworkChanged),
            res = Session::connect(&*self.platform, &self.log, &address, identity.clone(), credential.clone(), self.quit.child_token()) => res,
        } {
            Ok(session) => session,
            Err(Code::DeviceRevoked)
                if had_existing && matches!(credential, Credential::Password { .. }) =>
            {
                // Password verified on server, only the old stored device cert was revoked:
                // rotate to a fresh device certificate automatically instead of stranding the user.
                identity = Identity::new()?;
                tokio::select! {
                    _ = self.quit.cancelled() => return Err(Code::NotConnected),
                    _ = network_changed.changed() => return Err(Code::NetworkChanged),
                    res = Session::connect(&*self.platform, &self.log, &address, identity.clone(), credential, self.quit.child_token()) => res?,
                }
            }
            Err(err) => return Err(err),
        };
        let reconnecting = {
            let mut state = self.state.lock().unwrap();
            if network_changed.has_changed().unwrap_or(true) || self.quit.is_cancelled() {
                session.link.direct.close();
                return Err(Code::NetworkChanged);
            }
            if let Some(token) = &session.token {
                let mut next = state.local.clone();
                if next.identities.len() >= 128 && !next.identities.contains_key(member) {
                    return Err(Code::Limit);
                }
                next.identities.insert(member.to_owned(), identity);
                next.migrate_to_member(&session.member);
                next.session = Some(Login {
                    member: session.member.clone(),
                    token: token.clone(),
                });
                next.save(&self.dir)?;
                state.local = next;
            }
            let reconnecting = state.wanted;
            state.wanted = true;
            state.is_admin = session.is_admin;
            state.admin_token = session.admin_token.clone();
            if state.error != Some(Code::NetworkChanged) {
                state.error = None;
            }
            state.link = Some(session.link.clone());
            state.network_generation += 1;
            reconnecting
        };
        let event = if reconnecting { "reconnected" } else { "connected" };
        self.log.transition("ctl", format!(
            "{event} handshake_ms={} {}", started.elapsed().as_millis(), self.platform.network_summary()
        ));
        tokio::spawn(self.clone().incoming(session.link.clone()));
        session.spawn(self.clone());
        self.changed();
        Ok(())
    }

    fn disconnect(&self, keep_wanted: bool) {
        let link = {
            let mut state = self.state.lock().unwrap();
            state.wanted &= keep_wanted;
            state.view.clear();
            state.members.clear();
            state.latest.clear();
            state.profile_synced = false;
            state.forward_states.clear();
            state.admin_token = None;
            if !keep_wanted {
                state.is_admin = false;
            }
            for (_, r) in state.sharing.drain() {
                r.cancel.cancel();
            }
            state.link.take()
        };
        crate::admin_client::clear_pool();
        if let Some(link) = link {
            link.direct.close();
        }
        self.changed();
    }

    fn is_link(state: &State, link: &Arc<Link>) -> bool {
        state.link.as_ref().is_some_and(|l| Arc::ptr_eq(l, link))
    }

    pub(crate) fn paths_changed(&self, link: &Arc<Link>) {
        let mut state = self.state.lock().unwrap();
        if Self::is_link(&state, link) {
            state.network_generation += 1;
            self.bump_status();
        }
    }

    pub(super) fn peer_label(&self, peer_id: &str) -> String {
        let state = self.state.lock().unwrap();
        if let Some(o) = state.view.iter().find(|o| o.owner == peer_id) {
            return o
                .device
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(o.member.as_str())
                .to_owned();
        }
        if let Some(cached) = state.peer_names.get(peer_id) {
            return cached.clone();
        }
        peer_id.chars().take(8).collect()
    }

    pub(super) fn service_meta(&self, service_id: &str) -> (String, String) {
        let state = self.state.lock().unwrap();
        if let Some(o) = state.view.iter().find(|o| o.service.id == service_id) {
            let peer = o
                .device
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(o.member.as_str())
                .to_owned();
            return (o.service.name.clone(), peer);
        }
        if let Some(s) = state.local.shares().iter().find(|s| s.id == service_id) {
            return (s.name.clone(), self.device_name(&state.local));
        }
        (service_id.chars().take(8).collect(), String::new())
    }

    pub(crate) fn resolve_flow_info(
        &self,
        service_id: &str,
        peer_id: &str,
        src_port: Option<u16>,
    ) -> crate::traffic::ResolvedFlowInfo {
        let (service_name, svc_peer) = self.service_meta(service_id);
        let peer = if !peer_id.is_empty() {
            self.peer_label(peer_id)
        } else {
            svc_peer
        };
        let source = src_port.map(|port| match self.platform.tcp_client_process(port) {
            Some(proc) => format!("{proc} :{port}"),
            None => format!(":{port}"),
        });
        crate::traffic::ResolvedFlowInfo {
            service_name,
            peer,
            source,
        }
    }

    pub(crate) fn link_ended(&self, link: &Arc<Link>, error: Option<Code>) {
        let mut state = self.state.lock().unwrap();
        if !Self::is_link(&state, link) {
            return;
        }
        state.link = None;
        state.view.clear();
        state.members.clear();
        state.latest.clear();
        state.profile_synced = false;
        state.forward_states.clear();
        state.admin_token = None;
        for (_, r) in state.sharing.drain() {
            r.cancel.cancel();
        }
        if matches!(error, Some(Code::Unauthorized | Code::DeviceRevoked)) {
            state.wanted = false;
            state.is_admin = false;
            if let Some(session) = state.local.session.take()
                && error == Some(Code::DeviceRevoked)
            {
                state.local.identities.remove(&session.member);
            }
            let _ = state.local.save(&self.dir);
        }
        drop(state);
        crate::admin_client::clear_pool();
        if let Some(e) = error {
            self.report(e);
        }
        self.changed();
        self.reconnect.notify_one();
    }

    #[cfg(any(target_os = "macos", target_os = "android"))]
    pub(crate) async fn check_network(&self) {
        // Keep a trailing sample when the OS emits several changes in a burst.
        self.sample_network(true).await;
    }

    async fn refresh_network(&self) -> bool {
        self.sample_network(false).await
    }

    async fn sample_network(&self, callback: bool) -> bool {
        let mut sampled = self.network_probe.lock().await;
        let requested = Instant::now();
        if callback && sampled.elapsed() < Duration::from_millis(100) {
            let next = *sampled + Duration::from_millis(100);
            drop(sampled);
            tokio::time::sleep_until(next).await;
            sampled = self.network_probe.lock().await;
            if *sampled >= requested {
                return false;
            }
        } else if sampled.elapsed() < Duration::from_millis(100) {
            return false;
        }
        let p = self.platform.clone();
        let Ok(Ok(network)) = tokio::task::spawn_blocking(move || p.network()).await else {
            return false;
        };
        *sampled = Instant::now();
        let (link, wanted, was_sharing, previous, known, reasons) = {
            let mut state = self.state.lock().unwrap();
            if state.network == network {
                return false;
            }
            // DNS and unrelated virtual tunnel updates can require new split routes
            // without invalidating a healthy socket or physical-interface shares.
            let topology_changed = !state.network.same_underlay(&network);
            let physical_changed = !state.network.same_physical_underlay(&network);
            // A metric change can move one target to a different interface
            // without changing the default route or the set of route prefixes.
            let moved = state.sharing.values().any(|s| {
                let ranges = &s.publication.rules.ips;
                (state.network.routes != network.routes
                    && state.network.share_lan(ranges) != network.share_lan(ranges))
                    || state.local.share_moved(&s.publication, &state.network, &network)
            });
            if self.platform.same_transport(&state.network, &network)
                && (!physical_changed || state.sharing.is_empty())
                && !moved
            {
                if state.local.auto_share && state.local.active_share_count() > state.sharing.len() {
                    state.restore_pending = true;
                    self.reconnect.notify_one();
                }
                if topology_changed {
                    let prev_protected = state.network.protected_routes.len();
                    let next_protected = network.protected_routes.len();
                    let prev_dns = state.network.dns.len();
                    let next_dns = network.dns.len();
                    state.network = network;
                    state.network_generation += 1;
                    drop(state);
                    self.log.record_info("net", || {
                        format!(
                            "soft update protected={prev_protected}->{next_protected} dns={prev_dns}->{next_dns}"
                        )
                    });
                    self.changed();
                } else {
                    state.network = network;
                }
                return false;
            }
            let mut reasons = Vec::new();
            if !state.network.same_gateways(&network) {
                reasons.push("gw");
            }
            if state.network.addresses != network.addresses {
                reasons.push("addrs");
            }
            if !state.network.same_routes(&network) {
                reasons.push("routes");
            }
            if state.network.bind_index(None) != network.bind_index(None) {
                reasons.push("bind");
            }
            if moved {
                reasons.push("moved");
            }
            if reasons.is_empty() {
                reasons.push("transport");
            }
            state.network_generation += 1;
            self.network_epoch.send_replace(());
            let previous = std::mem::replace(&mut state.network, network);
            let was_sharing = !state.sharing.is_empty();
            state.restore_pending = false;
            for (_, s) in state.sharing.drain() {
                s.cancel.cancel();
            }
            state.view.clear();
            state.members.clear();
            state.latest.clear();
            state.profile_synced = false;
            state.admin_token = None;
            state.forward_states.clear();
            (
                state.link.take(),
                state.wanted,
                was_sharing,
                previous,
                state.network.known(),
                reasons,
            )
        };
        if let Some(link) = link {
            link.direct.close();
        }
        crate::admin_client::clear_pool();
        if wanted || was_sharing {
            let reason = reasons.join(",");
            let summary = self.platform.network_summary();
            let detail = if summary.is_empty() {
                format!("reason={reason}")
            } else {
                format!("reason={reason} {summary}")
            };
            self.log.transition("net", format!(
                "changed available={}->{} sharing={was_sharing} {detail}",
                previous.known(), known
            ));
        }
        self.log.record_info("net", || {
            let current = self.network();
            format!(
                "addrs={:?}->{:?} gw={}->{} protected={}->{} dns={}->{}",
                previous.addresses,
                current.addresses,
                previous.marker,
                current.marker,
                previous.protected_routes.len(),
                current.protected_routes.len(),
                previous.dns.len(),
                current.dns.len(),
            )
        });
        if was_sharing {
            self.report(Code::NetworkChanged);
        }
        self.changed();
        true
    }

    async fn route_worker(self: Arc<Self>) {
        let mut rx = self.changes.subscribe();
        let mut applied = Tun::default();
        let mut failures: u8 = 0;
        let mut last_build_err: Option<Code> = None;
        let mut reported_apply_err = false;
        let mut retry_state: Option<(Tun, Instant)> = None;
        let mut empty_deadline: Option<Instant> = None;
        let mut hold_until = None;
        let mut epoch = self.network_epoch.subscribe();
        loop {
            let (network, view, labels, control, wanted, awaiting_view, local_shares) = {
                let s = self.state.lock().unwrap();
                let same_network = !epoch.has_changed().unwrap_or(true);
                epoch.borrow_and_update();
                (
                    s.network.clone(),
                    s.view.clone(),
                    s.local.labels().to_vec(),
                    s.link.as_ref().map(|l| l.server_ip),
                    s.wanted,
                    same_network && s.link.as_ref().is_none_or(|link| !link.direct.membership.is_fresh()),
                    s.sharing
                        .values()
                        .flat_map(|sh| sh.publication.rules.ips.iter().copied())
                        .collect::<Vec<_>>(),
                )
            };
            if self.quit.is_cancelled() {
                break;
            }
            // A short control reconnect on the same network need not churn OS routes
            // or re-establish Android's VPN. No lease or directory is retained in
            // State: with_peer still rejects stale requests, including during this wait.
            let dns_ready = self.platform.alias_dns_ready();
            if wanted && awaiting_view && view.is_empty() && network.known()
                && !applied.routes.is_empty() && self.platform.access_ready()
                && (applied.dns.is_none() || dns_ready)
            {
                let now = Instant::now();
                let grace = self.platform.tun_teardown_grace().min(Duration::from_secs(3));
                let deadline = *hold_until.get_or_insert(now + grace);
                if now < deadline {
                    tokio::select! {
                        _ = self.quit.cancelled() => break,
                        _ = rx.changed() => continue,
                        _ = tokio::time::sleep_until(deadline) => continue,
                    }
                }
            }
            hold_until = None;
            let keep_empty = if self.platform.keep_empty_tun() {
                empty_deadline = None;
                wanted && network.known()
            } else if wanted && view.is_empty() && applied.address.is_some() {
                let grace = self.platform.tun_teardown_grace();
                if grace.is_zero() {
                    empty_deadline = None;
                    false
                } else {
                    let now = Instant::now();
                    let deadline = *empty_deadline.get_or_insert(now + grace);
                    if now < deadline {
                        true
                    } else {
                        empty_deadline = None;
                        false
                    }
                }
            } else {
                empty_deadline = None;
                false
            };
            let result = {
                let previous = self.routes.read().unwrap();
                Routes::build(
                    &previous,
                    &network,
                    view,
                    if dns_ready { &labels } else { &[] },
                    control,
                    keep_empty,
                    &local_shares,
                )
            };
            let (mut next, build_ok) = match result {
                Ok(next) => {
                    last_build_err = None;
                    (next, true)
                }
                Err(e) => {
                    if last_build_err != Some(e) {
                        last_build_err = Some(e);
                        self.log.record(
                            "ERR",
                            "route",
                            &format!(
                                "build failed err={e:?} routes={} addrs={:?}",
                                network.routes.len(),
                                network.addresses
                            ),
                        );
                    }
                    self.report(e);
                    (self.routes.read().unwrap().cleared(), false)
                }
            };
            let tun = next.tun.clone();
            let needs_apply = tun != applied || (tun.address.is_some() && !self.platform.access_ready());
            next.installed = !needs_apply;
            *self.routes.write().unwrap() = next;
            self.bump_status();
            let retry_at = if needs_apply {
                let now = Instant::now();
                if let Some((failed_tun, deadline)) = &retry_state
                    && *failed_tun == tun
                    && now < *deadline
                {
                    Some(*deadline)
                } else {
                    let p = self.platform.clone();
                    let update = tun.clone();
                    let apply_res = tokio::task::spawn_blocking(move || p.apply(&update)).await;
                    match apply_res {
                        Ok(Ok(())) => {
                            if failures > 0 || tun.address.is_some() {
                                self.log.record_info("tun", || {
                                    format!(
                                        "applied addr={:?} routes={} dns={:?}",
                                        tun.address,
                                        tun.routes.len(),
                                        tun.dns
                                    )
                                });
                            }
                            applied = tun;
                            failures = 0;
                            retry_state = None;
                            self.routes.write().unwrap().installed = true;
                            let mut state = self.state.lock().unwrap();
                            if state.error == Some(Code::Conflict)
                                || (reported_apply_err && state.error == Some(Code::Internal))
                            {
                                state.error = None;
                            }
                            drop(state);
                            reported_apply_err = false;
                            self.bump_status();
                            None
                        }
                        Ok(Err(err)) => {
                            failures = failures.saturating_add(1);
                            self.log.record(
                                "ERR",
                                "tun",
                                &format!("apply failed attempt={failures}: {err}"),
                            );
                            if failures >= 2 {
                                self.report(Code::Internal);
                                reported_apply_err = true;
                            }
                            let delay = Duration::from_secs(match failures {
                                0 | 1 => 2,
                                2 => 4,
                                3 => 8,
                                _ => 15,
                            });
                            let p = self.platform.clone();
                            let _ =
                                tokio::task::spawn_blocking(move || p.apply(&Tun::default())).await;
                            applied = Tun::default();
                            let cleared = self.routes.read().unwrap().cleared();
                            *self.routes.write().unwrap() = cleared;
                            self.bump_status();
                            let deadline = Instant::now() + delay;
                            retry_state = Some((tun, deadline));
                            Some(deadline)
                        }
                        Err(err) => {
                            failures = failures.saturating_add(1);
                            self.log
                                .record("ERR", "tun", &format!("apply panicked: {err}"));
                            if failures >= 2 {
                                self.report(Code::Internal);
                                reported_apply_err = true;
                            }
                            let p = self.platform.clone();
                            let _ =
                                tokio::task::spawn_blocking(move || p.apply(&Tun::default())).await;
                            applied = Tun::default();
                            let cleared = self.routes.read().unwrap().cleared();
                            *self.routes.write().unwrap() = cleared;
                            self.bump_status();
                            let deadline = Instant::now() + Duration::from_secs(2);
                            retry_state = Some((tun, deadline));
                            Some(deadline)
                        }
                    }
                }
            } else {
                failures = 0;
                retry_state = None;
                if build_ok {
                    let mut cleared = false;
                    {
                        let mut state = self.state.lock().unwrap();
                        if state.error == Some(Code::Conflict)
                            || (reported_apply_err && state.error == Some(Code::Internal))
                        {
                            state.error = None;
                            cleared = true;
                        }
                    }
                    reported_apply_err = false;
                    if cleared {
                        self.bump_status();
                    }
                }
                None
            };
            let wake_at = match (retry_at, empty_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            tokio::select! {
                _ = self.quit.cancelled() => break,
                _ = rx.changed() => {}
                _ = async {
                    if let Some(deadline) = wake_at {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        *self.routes.write().unwrap() = Routes::default();
        let p = self.platform.clone();
        let _ = tokio::task::spawn_blocking(move || p.apply(&Tun::default())).await;
        self.applied_shutdown.cancel();
    }

    async fn monitor(self: Arc<Self>) {
        #[cfg(target_os = "android")]
        const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
        #[cfg(not(target_os = "android"))]
        const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
        const LOG_PRUNE_INTERVAL: Duration = Duration::from_secs(600);

        let poll_every = self.platform.network_poll_interval();
        let mut last_network_poll = Instant::now();
        let mut cleanup = Instant::now();
        let mut dns_ready = self.platform.alias_dns_ready();
        let mut epoch = self.network_epoch.subscribe();
        let mut changes = self.changes.subscribe();
        let mut retry: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let (should_stop, ui_deadline, wants, restore_pending, active_link, network_known) = {
                let state = self.state.lock().unwrap();
                let has_work = self.has_work(&state);
                let stop = state.ui_until.is_none_or(|deadline| now >= deadline) && !has_work;
                let ui_dl = if has_work { None } else { state.ui_until };
                let wants = state.wanted
                    && state.link.is_none()
                    && state.local.session.is_some()
                    && (!self.platform.keep_empty_tun() || state.network.known());
                (
                    stop,
                    ui_dl,
                    wants,
                    state.restore_pending,
                    state.link.clone(),
                    state.network.known(),
                )
            };
            if should_stop {
                self.stop();
                return;
            }
            self.traffic.expire_if_idle();
            let poll_delay = if network_known {
                poll_every
            } else {
                Duration::from_secs(2)
            };
            if !network_known || last_network_poll.elapsed() >= poll_delay {
                last_network_poll = Instant::now();
                if self.refresh_network().await {
                    epoch.borrow_and_update();
                    retry = None;
                }
            }
            self.restore_shares();
            if self.platform.system_routing() {
                let ready = self.platform.alias_dns_ready();
                let reader_lost = !self.platform.access_ready() && {
                    let routes = self.routes.read().unwrap();
                    routes.installed && routes.tun.address.is_some()
                };
                if ready != dns_ready {
                    if ready {
                        self.log.record_info("dns", || "retrying alias DNS".into());
                    } else {
                        self.log
                            .record("WARN", "dns", "resolver unavailable; suspending alias DNS");
                    }
                    dns_ready = ready;
                    self.changed();
                } else if reader_lost {
                    self.changed();
                }
            }
            if cleanup.elapsed() >= LOG_PRUNE_INTERVAL {
                let log = self.log.clone();
                let _ = tokio::task::spawn_blocking(move || log.prune()).await;
                cleanup = Instant::now();
            }
            let quic_wake = active_link
                .as_ref()
                .and_then(|link| link.direct.prune_idle(QUIC_IDLE_TIMEOUT));
            if wants
                && retry.is_none_or(|i: Instant| i <= Instant::now())
                && let Ok(op) = self.operations.clone().try_lock_owned()
            {
                retry = Some(Instant::now() + Duration::from_secs(5));
                let this = self.clone();
                tokio::spawn(async move {
                    let _op = op;
                    {
                        let mut s = this.state.lock().unwrap();
                        if !s.wanted || s.link.is_some() || this.quit.is_cancelled() {
                            return;
                        }
                        s.restore_pending = s.local.auto_share && s.local.has_active_shares();
                    }
                    if let Err(e) = this.resume().await {
                        this.report(e);
                    }
                    this.monitor_wake.notify_one();
                });
            }

            let now = Instant::now();
            let mut next_wake = cleanup + LOG_PRUNE_INTERVAL;
            let next_net = last_network_poll
                + if self.network_known() {
                    poll_every
                } else {
                    Duration::from_secs(2)
                };
            next_wake = next_wake.min(next_net);
            if let Some(dl) = ui_deadline {
                next_wake = next_wake.min(dl);
            }
            if wants {
                next_wake = next_wake.min(retry.unwrap_or(now + Duration::from_secs(5)));
            }
            if restore_pending || self.traffic.is_enabled() {
                next_wake = next_wake.min(now + Duration::from_secs(2));
            }
            if self.platform.system_routing() && !dns_ready {
                next_wake = next_wake.min(now + Duration::from_secs(5));
            }
            if let Some(dl) = quic_wake {
                next_wake = next_wake.min(dl.into());
            }

            tokio::select! {
                _ = self.quit.cancelled() => return,
                _ = tokio::time::sleep_until(next_wake) => {}
                // An immediate close after Welcome must not cause a tight dial loop.
                // Only an actual network change invalidates the current retry delay.
                _ = self.reconnect.notified() => {}
                _ = self.monitor_wake.notified() => {}
                _ = changes.changed() => {}
                _ = epoch.changed() => {
                    retry = None;
                    last_network_poll = Instant::now();
                }
            }
        }
    }

    pub fn stop(&self) {
        self.quit.cancel();
        self.disconnect(false);
    }

    pub async fn wait_stopped(&self) {
        self.quit.cancelled().await;
        self.applied_shutdown.cancelled().await;
        self.forwards_shutdown.cancelled().await;
    }
}
