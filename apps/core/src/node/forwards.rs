use super::{Core, types::COPY_BUF, types::ForwardHandle, types::ForwardKey};
use crate::traffic::{FlowKind, FlowSpec};
use fesen_proto::{Code, LocalForwardStatus, Open};
use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::copy_bidirectional_with_sizes,
    net::TcpListener,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

impl Core {
    pub(super) async fn forward_worker(self: Arc<Self>) {
        let mut rx = self.changes.subscribe();
        let mut epoch = self.network_epoch.subscribe();
        let mut hold_until: Option<Instant> = None;
        loop {
            if self.quit.is_cancelled() {
                break;
            }
            let (wanted, online, same_network) = {
                let s = self.state.lock().unwrap();
                let same_network = !epoch.has_changed().unwrap_or(true);
                epoch.borrow_and_update();
                let online = s
                    .link
                    .as_ref()
                    .is_some_and(|l| l.direct.membership.is_fresh());
                (s.wanted, online, same_network)
            };
            // Mirror route_worker: a brief control reconnect on the same network
            // need not churn 127.0.0.1 listeners. Active streams are cancelled
            // by link.direct.close(), and with_peer still rejects stale opens.
            if wanted && !online && same_network && !self.forwards_lock.lock().await.is_empty() {
                let now = Instant::now();
                let grace = self
                    .platform
                    .tun_teardown_grace()
                    .min(Duration::from_secs(3));
                if !grace.is_zero() {
                    let deadline = *hold_until.get_or_insert(now + grace);
                    if now < deadline {
                        tokio::select! {
                            _ = self.quit.cancelled() => break,
                            _ = rx.changed() => continue,
                            _ = tokio::time::sleep_until(deadline) => continue,
                        }
                    }
                }
            }
            hold_until = None;
            self.reconcile_forwards().await;
            tokio::select! {
                _ = self.quit.cancelled() => break,
                _ = rx.changed() => {},
            }
        }
        {
            let mut listeners = self.forwards_lock.lock().await;
            let drained: Vec<_> = listeners.drain().map(|(_, h)| h).collect();
            for h in &drained {
                h.cancel.cancel();
            }
            futures_util::future::join_all(
                drained
                    .into_iter()
                    .map(|h| timeout(Duration::from_millis(200), h.closed)),
            )
            .await;
        }
        self.state.lock().unwrap().forward_states.clear();
        self.bump_status();
        self.forwards_shutdown.cancel();
    }

    pub(super) async fn reconcile_forwards(self: &Arc<Self>) {
        let mut listeners = self.forwards_lock.lock().await;
        let (online, configured, view) = {
            let mut state = self.state.lock().unwrap();
            let online = !self.quit.is_cancelled()
                && state.wanted
                && state
                    .link
                    .as_ref()
                    .is_some_and(|l| l.direct.membership.is_fresh());
            let view = state.view.clone();
            if online && let Ok(mappings) = state.local.forwards_mut() {
                for mapping in mappings {
                    if let Some(binding) = &mapping.binding
                        && binding.port == mapping.target_port
                        && let Some(offer) = view.iter().find(|o| o.service.id == mapping.service)
                        && let Some(ip) = offer.bound_ip(binding)
                    {
                        mapping.target_ip = ip;
                    }
                }
            }
            (online, state.local.forwards().to_vec(), view)
        };
        if !online {
            let drained: Vec<_> = listeners.drain().map(|(_, h)| h).collect();
            for h in &drained {
                h.cancel.cancel();
            }
            futures_util::future::join_all(
                drained
                    .into_iter()
                    .map(|h| timeout(Duration::from_millis(200), h.closed)),
            )
            .await;
            let mut state = self.state.lock().unwrap();
            if !state.forward_states.is_empty() {
                state.forward_states.clear();
                drop(state);
                self.bump_status();
            }
            return;
        }
        let mut desired: HashMap<ForwardKey, (String, u16)> = HashMap::new();
        let mut used_ports: HashSet<u16> = HashSet::new();
        for m in &configured {
            used_ports.insert(m.local_port);
            if let Some(o) = view.iter().find(|o| {
                o.service.id == m.service && o.service.rules.allows(m.target_ip, m.target_port)
                    && m.binding.as_ref().is_none_or(|b| b.port == m.target_port && o.bound_ip(b) == Some(m.target_ip))
            }) {
                desired.insert(
                    (m.service.clone(), m.target_ip, m.target_port),
                    (o.owner.clone(), m.local_port),
                );
            }
        }
        let stale: Vec<ForwardKey> = listeners
            .iter()
            .filter(|(k, h)| {
                desired
                    .get(*k)
                    .is_none_or(|(owner, port)| &h.owner != owner || h.local_port != *port)
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut removed = Vec::with_capacity(stale.len());
        for k in stale {
            if let Some(handle) = listeners.remove(&k) {
                handle.cancel.cancel();
                removed.push(handle);
            }
        }
        futures_util::future::join_all(
            removed
                .into_iter()
                .map(|h| timeout(Duration::from_millis(200), h.closed)),
        )
        .await;
        let mut states = HashMap::new();
        for m in configured {
            let key = (m.service.clone(), m.target_ip, m.target_port);
            let Some((owner, local_port)) = desired.get(&key).cloned() else {
                states.insert(
                    key,
                    LocalForwardStatus {
                        service: m.service,
                        target_ip: m.target_ip,
                        target_port: m.target_port,
                        local_port: m.local_port,
                        active: false,
                        error: Some(Code::Offline),
                        suggested_port: None,
                    },
                );
                continue;
            };
            if listeners.contains_key(&key) {
                states.insert(
                    key,
                    LocalForwardStatus {
                        service: m.service,
                        target_ip: m.target_ip,
                        target_port: m.target_port,
                        local_port,
                        active: true,
                        error: None,
                        suggested_port: None,
                    },
                );
                continue;
            }
            match std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, local_port)) {
                Ok(std_listener) if std_listener.set_nonblocking(true).is_ok() => {
                    if let Ok(listener) = TcpListener::from_std(std_listener) {
                        let cancel = self.quit.child_token();
                        let (closed_tx, closed) = tokio::sync::oneshot::channel();
                        let core = self.clone();
                        let svc = m.service.clone();
                        let target = SocketAddrV4::new(m.target_ip, m.target_port);
                        let own = owner.clone();
                        let tok = cancel.clone();
                        let spec = ForwardSpec {
                            owner: own,
                            service: svc,
                            target,
                            local_port,
                        };
                        tokio::spawn(async move {
                            core.accept_forward_loop(listener, spec, tok, closed_tx)
                                .await;
                        });
                        listeners.insert(
                            key.clone(),
                            ForwardHandle {
                                owner,
                                local_port,
                                cancel,
                                closed,
                            },
                        );
                        states.insert(
                            key,
                            LocalForwardStatus {
                                service: m.service,
                                target_ip: m.target_ip,
                                target_port: m.target_port,
                                local_port,
                                active: true,
                                error: None,
                                suggested_port: None,
                            },
                        );
                    } else {
                        let suggested = suggest_free_port(Some(local_port), &used_ports);
                        states.insert(
                            key,
                            LocalForwardStatus {
                                service: m.service,
                                target_ip: m.target_ip,
                                target_port: m.target_port,
                                local_port,
                                active: false,
                                error: Some(Code::Conflict),
                                suggested_port: suggested,
                            },
                        );
                    }
                }
                _ => {
                    let suggested = suggest_free_port(Some(local_port), &used_ports);
                    states.insert(
                        key,
                        LocalForwardStatus {
                            service: m.service,
                            target_ip: m.target_ip,
                            target_port: m.target_port,
                            local_port,
                            active: false,
                            error: Some(Code::Conflict),
                            suggested_port: suggested,
                        },
                    );
                }
            }
        }
        let mut state = self.state.lock().unwrap();
        if state.forward_states != states {
            state.forward_states = states;
            drop(state);
            self.bump_status();
        }
    }

    async fn accept_forward_loop(
        self: Arc<Self>,
        listener: TcpListener,
        spec: ForwardSpec,
        cancel: CancellationToken,
        closed_tx: tokio::sync::oneshot::Sender<()>,
    ) {
        let slots = Arc::new(tokio::sync::Semaphore::new(64));
        loop {
            let conn = tokio::select! {
                _ = cancel.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((mut client, client_addr)) = conn else { break };
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let _ = client.set_nodelay(true);
            let core = self.clone();
            let owner = spec.owner.clone();
            let service = spec.service.clone();
            let target = spec.target;
            let local_port = spec.local_port;
            let src_port = client_addr.port();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let flow_cancel = cancel.child_token();
                let mut flow = core.traffic.register(FlowSpec {
                    kind: FlowKind::OutboundForward,
                    service: service.clone(),
                    peer_id: owner.clone(),
                    peer_member: String::new(),
                    src_port: Some(src_port),
                    target,
                    local_port: Some(local_port),
                    cancel: flow_cancel.clone(),
                });
                let res = tokio::select! {
                    biased;
                    _ = flow_cancel.cancelled() => {
                        flow.close_stopped(|id| core.peer_label(id));
                        Ok(())
                    }
                    res = core.with_peer(FlowKind::OutboundForward.tag(), &owner, Open { service, target }, async |tx, rx, _| {
                        let mut remote = flow.wrap(tokio::io::join(rx, tx));
                        let _ = copy_bidirectional_with_sizes(&mut client, &mut remote, COPY_BUF, COPY_BUF).await;
                        Ok(())
                    }) => res,
                };
                if let Err(code) = res {
                    flow.close_error(&format!("{code:?}"), |id| core.peer_label(id));
                }
            });
        }
        drop(listener);
        let _ = closed_tx.send(());
    }
}

struct ForwardSpec {
    owner: String,
    service: String,
    target: SocketAddrV4,
    local_port: u16,
}

pub(super) fn suggest_free_port(preferred: Option<u16>, used: &HashSet<u16>) -> Option<u16> {
    let is_free = |port: u16| {
        port != 0
            && !used.contains(&port)
            && std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).is_ok()
    };
    if let Some(p) = preferred {
        let base = if p < 1024 {
            10000u16.saturating_add(p).max(1024)
        } else {
            p
        };
        for offset in 0..=40u16 {
            if let Some(candidate) = base.checked_add(offset)
                && is_free(candidate)
            {
                return Some(candidate);
            }
        }
    }
    for candidate in 18000..=18060u16 {
        if is_free(candidate) {
            return Some(candidate);
        }
    }
    for _ in 0..16 {
        if let Ok(listener) =
            std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            && let Ok(addr) = listener.local_addr()
            && !used.contains(&addr.port())
        {
            return Some(addr.port());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::Link,
        direct::Direct,
        local::Identity,
        node::Command,
        platform::{Network, Platform, Tun},
    };
    use fesen_acl::Rules;
    use fesen_proto::{Offering, Peer, Publication, ShareScope, View};
    use std::io;

    struct GracePlatform {
        grace: Duration,
        allow_socket: bool,
    }

    impl Platform for GracePlatform {
        fn tun_teardown_grace(&self) -> Duration {
            self.grace
        }
        fn system_routing(&self) -> bool {
            false
        }
        fn network(&self) -> io::Result<Network> {
            Ok(Network {
                marker: "lan".into(),
                addresses: vec![Ipv4Addr::new(192, 0, 2, 10)],
                ..Network::default()
            })
        }
        fn protect(&self, _: &socket2::Socket, _: Option<Ipv4Addr>) -> io::Result<()> {
            if self.allow_socket {
                Ok(())
            } else {
                Err(io::Error::other("offline"))
            }
        }
        fn apply(&self, _: &Tun) -> io::Result<()> {
            Ok(())
        }
        fn write_packet(&self, _: &[u8]) {}
        fn set_input(&self, _: tokio::sync::mpsc::Sender<Vec<u8>>) {}
    }

    #[tokio::test]
    async fn brief_same_network_reconnect_keeps_local_forward_listener_bound() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(GracePlatform {
            grace: Duration::from_millis(250),
            allow_socket: false,
        });
        let core = Core::new(dir.path().to_path_buf(), platform.clone(), true).unwrap();
        let identity = Identity::new().unwrap();
        let direct = Direct::new(
            identity.clone(),
            &GracePlatform {
                grace: Duration::ZERO,
                allow_socket: true,
            },
            CancellationToken::new(),
            false,
        )
        .unwrap();
        let link = Link::isolated(direct);
        let service_id = "0123456789abcdef0123456789abcdef".to_owned();
        let target_ip = Ipv4Addr::new(198, 51, 100, 30);
        let view = View {
            peers: vec![Peer {
                id: "publisher".into(),
                certificate: identity.cert,
                generation: 1,
                member: "alice".into(),
            }],
            services: vec![Offering {
                owner: "publisher".into(),
                member: "alice".into(),
                device: Some("Host".into()),
                device_os: None,
                service: Publication {
                    follow_local: false,
                    id: service_id.clone(),
                    name: "Web".into(),
                    http: true,
                    kind: Some(fesen_proto::ServiceKind::Http),
                    host_os: None,
                    rules: Rules::parse("198.51.100.30", "8080").unwrap(),
                    scope: ShareScope::Group,
                },
            }],
            members: vec![],
        };
        {
            let mut s = core.state.lock().unwrap();
            s.local.server = "http://127.0.0.1:1/".into();
            s.local.session = Some(crate::local::Login {
                member: "alice".into(),
                token: "tok".into(),
            });
            s.wanted = true;
            s.link = Some(link.clone());
        }
        core.update_view(&link, view.clone());
        let local_port = suggest_free_port(None, &HashSet::new()).unwrap();
        core.execute(Command::SetLocalForward {
            service: service_id.clone(),
            target_ip,
            target_port: 8080,
            local_port,
        })
        .await
        .unwrap();
        assert!(core.status().forwards.iter().any(|f| f.local_port == local_port && f.active));

        // Brief control disconnect on the same network keeps the listener bound during grace.
        core.link_ended(&link, Some(Code::NotConnected));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, local_port)).is_err(),
            "listener should stay bound during reconnect grace"
        );

        // Reconnecting before grace expires restores active state without rebinding.
        {
            let mut s = core.state.lock().unwrap();
            s.link = Some(link.clone());
        }
        core.update_view(&link, view);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !core.status().forwards.iter().any(|f| f.local_port == local_port && f.active) {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Staying disconnected past the grace window releases the local port cleanly.
        core.link_ended(&link, Some(Code::NotConnected));
        let deadline = Instant::now() + Duration::from_secs(2);
        while std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, local_port)).is_err() {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        core.stop();
        core.wait_stopped().await;
    }
}
