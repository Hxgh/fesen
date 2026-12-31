use super::{
    Command, Core, HostServiceInput,
    types::Sharing,
};
use crate::{
    control::Link,
    direct,
    local::{Identity, Local, Login},
    platform::{Network, Platform, Tun},
};
use fesen_acl::Rules;
use fesen_proto::{
    Code, HostOs, MemberSummary, Offering, Open, Peer, Publication, ServiceKind, ShareScope, View,
};
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::time::timeout;

struct LocalPlatform;
impl Platform for LocalPlatform {
    fn network(&self) -> io::Result<Network> {
        Ok(Network {
            marker: "test".into(),
            addresses: vec![Ipv4Addr::new(10, 0, 0, 1)],
            ..Network::default()
        })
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

#[tokio::test]
async fn closing_old_flows_does_not_hide_the_sharing_pause() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), false).unwrap();
    core.report(Code::NetworkChanged);
    core.report(Code::Offline);
    core.report(Code::NotConnected);
    core.report(Code::TargetTimeout);
    core.report(Code::DirectFailed);
    assert_eq!(core.status().error, Some(Code::NetworkChanged));
    core.clear_flow_error();
    assert_eq!(core.status().error, Some(Code::NetworkChanged));
    core.execute(Command::Stop).await.unwrap();
    core.report(Code::Offline);
    assert_eq!(core.status().error, Some(Code::Offline));
    core.clear_flow_error();
    assert_eq!(core.status().error, None);
    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn transient_platform_network_error_preserves_underlay() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FlakyPlatform(AtomicBool);
    impl Platform for FlakyPlatform {
        fn network(&self) -> io::Result<Network> {
            if self.0.load(Ordering::Acquire) {
                return Err(io::Error::other("transient route table glitch"));
            }
            Ok(Network {
                marker: "stable".into(),
                addresses: vec![Ipv4Addr::new(10, 0, 0, 1)],
                ..Network::default()
            })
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

    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(FlakyPlatform(AtomicBool::new(false)));
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    assert_eq!(core.network().marker, "stable");

    platform.0.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!core.refresh_network().await);
    assert_eq!(core.network().marker, "stable");
    assert_ne!(core.status().error, Some(Code::NetworkChanged));

    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn peer_leaving_the_directory_is_not_a_global_connection_failure() {
    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(LocalPlatform);
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    let direct = direct::Direct::new(
        Identity::new().unwrap(),
        &*platform,
        core.quit.child_token(),
        false,
    )
    .unwrap();
    let link = Link::isolated(direct);
    core.state.lock().unwrap().link = Some(link.clone());
    let view = View {
        peers: vec![Peer {
            id: "peer".into(),
            certificate: Identity::new().unwrap().cert,
            generation: 0,
        member: String::new(),
        }],
        services: vec![Offering {
            owner: "peer".into(),
            member: "member".into(),
            device: None,
            device_os: None,
            service: Publication {
                follow_local: false,
                id: "fixture".into(),
                name: "Site".into(),
                http: true,
                kind: None,
                host_os: None,
                rules: Rules::parse("198.51.100.2", "80").unwrap(),
                scope: ShareScope::Group,
            },
        }],
        members: vec![],
    };
    core.update_view(&link, view.clone());
    assert_eq!(core.status().services.len(), 1);
    let before = core.status();
    core.update_view(&link, view.clone());
    assert_eq!(core.status().network_generation, before.network_generation);
    let mut changed = view.clone();
    changed.peers[0].generation += 1;
    core.update_view(&link, changed);
    let after = core.poll_status(true, before.version).unwrap().unwrap();
    assert_ne!(after.network_generation, before.network_generation);
    core.update_view(&link, View::default());
    assert!(core.status().services.is_empty());
    assert_eq!(core.status().error, None);
    core.update_view(&link, view);
    assert_eq!(core.status().services.len(), 1);
    assert_eq!(core.status().error, None);
    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn publisher_rechecks_each_open_on_the_same_authenticated_connection() {
    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(LocalPlatform);
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    let owner = Identity::new().unwrap();
    let member = Identity::new().unwrap();
    let server =
        direct::Direct::new(owner.clone(), &*platform, core.quit.child_token(), false).unwrap();
    let destination = SocketAddrV4::new(Ipv4Addr::LOCALHOST, server.local_port());
    let verified =
        direct::Direct::new(member.clone(), &*platform, core.quit.child_token(), false).unwrap();
    let rogue = direct::Direct::new(
        Identity::new().unwrap(),
        &*platform,
        core.quit.child_token(),
        false,
    )
    .unwrap();
    let link = Link::isolated(server.clone());
    server.renew(vec![Peer {
        id: "reader".into(),
        certificate: member.cert,
        generation: 0,
        member: String::new(),
    }]);
    for node in [&verified, &rogue] {
        node.renew(vec![Peer {
            id: link.id.clone(),
            certificate: owner.cert.clone(),
            generation: 0,
        member: String::new(),
        }]);
    }
    let service = Publication {
        follow_local: false,
        id: "0123456789abcdef0123456789abcdef".into(),
        name: "Test".into(),
        rules: Rules::parse("198.51.100.2", "443").unwrap(),
        http: false,
        kind: None,
        host_os: None,
        scope: ShareScope::Group,
    };
    {
        let mut state = core.state.lock().unwrap();
        state.link = Some(link.clone());
        state.sharing.insert(
            service.id.clone(),
            Sharing {
                publication: service.clone(),
                cancel: server.cancel.child_token(),
            },
        );
    }
    tokio::spawn(core.clone().incoming(link.clone()));
    let (conn, _) = verified
        .connect(&link.id, || async { Ok(vec![destination.into()]) })
        .await
        .unwrap();
    for target in ["198.51.100.2:444", "198.51.100.3:443"] {
        assert!(matches!(
            direct::open(
                &conn,
                &Open {
                    service: service.id.clone(),
                    target: target.parse().unwrap()
                }
            )
            .await,
            Err(Code::Unauthorized)
        ));
    }
    core.restrict_local();
    assert!(matches!(
        direct::open(
            &conn,
            &Open {
                service: service.id.clone(),
                target: "198.51.100.2:443".parse().unwrap(),
            }
        )
        .await,
        Err(Code::Unauthorized)
    ));
    if let Ok((untrusted, _)) = rogue
        .connect(&link.id, || async { Ok(vec![destination.into()]) })
        .await
    {
        let response = direct::open(
            &untrusted,
            &Open {
                service: service.id,
                target: "198.51.100.2:443".parse().unwrap(),
            },
        )
        .await;
        assert!(matches!(response, Err(Code::DirectFailed)));
    }
    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn detached_idle_core_shuts_down_and_releases_loopback_ipc() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), false).unwrap();
    #[cfg(not(windows))]
    {
        let ipc = crate::ipc::Endpoint::bind(dir.path()).await.unwrap();
        let task = tokio::spawn(ipc.serve(core.clone()));
        let result =
            crate::ipc::request(dir.path(), &serde_json::json!({"op":"status", "ui":true}))
                .await
                .unwrap();
        assert_eq!(result["data"]["background"], false);
        core.execute(Command::Detach).await.unwrap();
        let _ = core.execute(Command::Status { ui: true }).await;
        timeout(Duration::from_secs(4), task)
            .await
            .unwrap()
            .unwrap();
        assert!(!dir.path().join("ipc.json").exists());
    }
    #[cfg(windows)]
    {
        core.execute(Command::Detach).await.unwrap();
        let _ = core.execute(Command::Status { ui: true }).await;
        timeout(Duration::from_secs(4), core.wait_stopped())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn connected_keep_access_core_survives_detach_and_stops_after_stop() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), true).unwrap();
    core.state.lock().unwrap().wanted = true;
    core.execute(Command::Detach).await.unwrap();
    assert!(core.status().background);
    tokio::time::sleep(Duration::from_millis(2300)).await;
    assert!(!core.quit.is_cancelled());

    core.execute(Command::Stop).await.unwrap();
    assert!(!core.status().background);
    timeout(Duration::from_secs(4), core.wait_stopped())
        .await
        .unwrap();
}

#[tokio::test]
async fn start_only_retries_transient_errors_and_stop_cancels_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), true).unwrap();
    assert_eq!(core.execute(Command::Start).await.err(), Some(Code::Unauthorized));
    assert!(!core.status().running);
    {
        let mut state = core.state.lock().unwrap();
        state.local.server = "invalid://".into();
        state.local.session = Some(Login {
            member: "alice".into(),
            token: "token".into(),
        });
    }
    assert_eq!(core.execute(Command::Start).await.err(), Some(Code::Invalid));
    assert!(!core.status().running);

    // Interrupt a real handshake while the startup network is settling.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    core.state.lock().unwrap().local.server = format!("http://{}", listener.local_addr().unwrap());
    let start = tokio::spawn({
        let core = core.clone();
        async move { core.execute(Command::Start).await }
    });
    let _socket = timeout(Duration::from_secs(3), listener.accept()).await.unwrap().unwrap();
    core.network_epoch.send_replace(());
    assert_eq!(start.await.unwrap().err(), Some(Code::NotConnected));
    let status = core.status();
    assert!(status.running && status.background && !status.online);
    assert_eq!(status.error, Some(Code::NotConnected));

    drop(listener);
    core.execute(Command::Stop).await.unwrap();
    assert!(!core.status().running);
    assert_eq!(core.status().error, None);
    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn save_host_merges_ports_propagates_os_and_enforces_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), false).unwrap();

    assert_eq!(
        core.execute(Command::ProbeHost {
            ip: Ipv4Addr::new(198, 51, 100, 35),
            extra_ports: vec![],
            ports: vec![],
            deep: false,
        })
        .await
        .err(),
        Some(Code::NotConnected)
    );

    core.state.lock().unwrap().local.session = Some(Login {
        member: "alice".into(),
        token: "t".repeat(64),
    });

    assert_eq!(
        core.execute(Command::SaveHost {
            follow_local: false,
            ip: Ipv4Addr::LOCALHOST,
            old_ip: None,
            name: "bad".into(),
            host_os: Some(HostOs::Windows),
            services: vec![HostServiceInput {
                port: 22,
                kind: ServiceKind::Ssh,
                scope: ShareScope::Group,
            }],
            publish: false,
            replace: false,
            old_host_name: None,
        })
        .await
        .err(),
        Some(Code::Invalid)
    );
    assert_eq!(
        core.execute(Command::SaveHost {
            follow_local: false,
            ip: Ipv4Addr::new(198, 51, 100, 35),
            old_ip: None,
            name: "dup".into(),
            host_os: None,
            services: vec![
                HostServiceInput {
                    port: 22,
                    kind: ServiceKind::Ssh,
                scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 22,
                    kind: ServiceKind::Tcp,
                    scope: ShareScope::Group,
                },
            ],
            publish: false,
            replace: false,
            old_host_name: None,
        })
        .await
        .err(),
        Some(Code::Invalid)
    );

    let s1 = core
        .execute(Command::Save {
            follow_local: false,
            id: None,
            name: "old-name".into(),
            ips: "198.51.100.35".into(),
            ports: "80".into(),
            http: true,
            kind: None,
            host_os: None,
            scope: ShareScope::Group,
            republish: false,
        })
        .await
        .unwrap();
    assert_eq!(s1.shares.len(), 1);
    let original_id = s1.shares[0].id.clone();

    let s2 = core
        .execute(Command::SaveHost {
            follow_local: false,
            ip: Ipv4Addr::new(198, 51, 100, 35),
            old_ip: None,
            name: "WinHost".into(),
            host_os: Some(HostOs::Windows),
            services: vec![
                HostServiceInput {
                    port: 22,
                    kind: ServiceKind::Ssh,
                scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 3389,
                    kind: ServiceKind::Rdp,
                    scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 80,
                    kind: ServiceKind::Http,
                    scope: ShareScope::Group,
                },
            ],
            publish: false,
            replace: false,
            old_host_name: None,
        })
        .await
        .unwrap();
    assert_eq!(s2.shares.len(), 3);
    let http_entry = s2.shares.iter().find(|s| s.id == original_id).unwrap();
    assert_eq!(http_entry.name, "WinHost");
    assert_eq!(http_entry.kind, Some(ServiceKind::Http));
    assert!(http_entry.http);
    assert!(s2.shares.iter().all(|s| s.host_os == Some(HostOs::Windows)));

    // Removing both SSH and RDP clears the host_os badge from the remaining HTTP share.
    for s in s2.shares.iter().filter(|s| s.id != original_id) {
        core.execute(Command::Remove { id: s.id.clone() })
            .await
            .unwrap();
    }
    let s3 = core.status();
    assert_eq!(s3.shares.len(), 1);
    assert_eq!(s3.shares[0].id, original_id);
    assert_eq!(s3.shares[0].host_os, None);

    // Switching local session to another member isolates shares cleanly, and switching back restores them.
    core.state.lock().unwrap().local.session = Some(Login {
        member: "bob".into(),
        token: "b".repeat(64),
    });
    assert!(core.status().shares.is_empty());
    core.state.lock().unwrap().local.session = Some(Login {
        member: "alice".into(),
        token: "t".repeat(64),
    });
    assert_eq!(core.status().shares.len(), 1);
    assert_eq!(core.status().shares[0].id, original_id);

    // Verify legacy flat device.json migrates automatically into accounts[member].
    let legacy_dir = tempfile::tempdir().unwrap();
    let legacy_json = serde_json::json!({
        "server": "https://example.com/",
        "session": { "member": "alice", "token": "a".repeat(64) },
        "shares": [{
            "id": original_id,
            "name": "Legacy",
            "rules": {
                "ips": [{ "start": "198.51.100.35", "end": "198.51.100.35" }],
                "ports": [{ "start": 80, "end": 80 }]
            },
            "http": true
        }]
    });
    crate::local::save(
        &legacy_dir.path().join("device.json"),
        legacy_json.to_string().as_bytes(),
    )
    .unwrap();
    let migrated = Local::load(legacy_dir.path()).unwrap();
    assert!(migrated.shares.is_empty());
    assert_eq!(migrated.shares().len(), 1);
    assert_eq!(migrated.shares()[0].name, "Legacy");

    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn stopping_access_closes_a_local_fallback_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(LocalPlatform);
    let core = Core::new(dir.path().into(), platform.clone(), false).unwrap();
    let direct = direct::Direct::new(
        Identity::new().unwrap(),
        &*platform,
        core.quit.child_token(),
        false,
    )
    .unwrap();
    core.state.lock().unwrap().link = Some(Link::isolated(direct));
    let local = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let std::net::SocketAddr::V4(target) = local.local_addr().unwrap() else {
        unreachable!();
    };
    let (mut app, stream) = tokio::io::duplex(1024);
    let forward = tokio::spawn({
        let core = core.clone();
        async move { core.forward(stream, target).await }
    });
    let (mut target, _) = timeout(Duration::from_secs(2), local.accept())
        .await
        .unwrap()
        .unwrap();
    app.write_all(b"ok").await.unwrap();
    let mut data = [0; 2];
    timeout(Duration::from_secs(2), target.read_exact(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data, b"ok");
    core.execute(Command::Stop).await.unwrap();
    timeout(Duration::from_secs(2), forward)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(app.read(&mut data).await.unwrap(), 0);
    assert!(!core.status().background);
    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn probe_host_can_be_cancelled_and_immediately_releases_lock() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), false).unwrap();
    core.state.lock().unwrap().local.session = Some(Login {
        member: "alice".into(),
        token: "t".repeat(64),
    });

    let task = tokio::spawn({
        let core = core.clone();
        async move {
            core.execute(Command::ProbeHost {
                ip: Ipv4Addr::new(198, 51, 100, 99),
                extra_ports: vec![],
                ports: vec![],
                deep: true,
            })
            .await
        }
    });
    while core.probe_cancel.lock().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    core.execute(Command::CancelProbeHost).await.unwrap();
    let res = timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(res.host_probe.unwrap().cancelled);

    // Lock is already free right after CancelProbeHost completes.
    let quick = core
        .execute(Command::ProbeHost {
            ip: Ipv4Addr::new(198, 51, 100, 99),
            extra_ports: vec![],
            ports: [80].into(),
            deep: false,
        })
        .await;
    assert!(quick.is_ok());

    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn host_replace_edit_and_remove_many_manage_full_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), false).unwrap();
    core.state.lock().unwrap().local.session = Some(Login {
        member: "alice".into(),
        token: "t".repeat(64),
    });

    let host_ip = Ipv4Addr::new(198, 51, 100, 50);
    let s1 = core
        .execute(Command::SaveHost {
            follow_local: false,
            ip: host_ip,
            old_ip: None,
            name: "Server-A".into(),
            host_os: Some(HostOs::Linux),
            services: vec![
                HostServiceInput {
                    port: 22,
                    kind: ServiceKind::Ssh,
                scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 80,
                    kind: ServiceKind::Tcp,
                    scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 8080,
                    kind: ServiceKind::Http,
                    scope: ShareScope::Group,
                },
            ],
            publish: false,
            replace: false,
            old_host_name: None,
        })
        .await
        .unwrap();
    assert_eq!(s1.shares.len(), 3);
    let id_80 = s1
        .shares
        .iter()
        .find(|s| s.rules.ports[0].start == 80)
        .unwrap()
        .id
        .clone();

    // Give port 80 a custom subname and change it via Command::Save.
    let s2 = core
        .execute(Command::Save {
            follow_local: false,
            id: Some(id_80.clone()),
            name: "Web Gateway".into(),
            ips: "198.51.100.50".into(),
            ports: "80".into(),
            http: true,
            kind: Some(ServiceKind::Http),
            host_os: Some(HostOs::Linux),
            scope: ShareScope::Group,
            republish: false,
        })
        .await
        .unwrap();
    assert_eq!(
        s2.shares.iter().find(|s| s.id == id_80).unwrap().name,
        "Web Gateway"
    );

    // Manage Host with replace=true: remove 22 (SSH), keep 80 (preserve custom name "Web Gateway"),
    // rename host-named 8080 -> "Server-B" & upgrade kind, add 443 (HTTPS).
    let s3 = core
        .execute(Command::SaveHost {
            follow_local: false,
            ip: host_ip,
            old_ip: Some(host_ip),
            name: "Server-B".into(),
            host_os: None,
            services: vec![
                HostServiceInput {
                    port: 80,
                    kind: ServiceKind::Http,
                    scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 8080,
                    kind: ServiceKind::Https,
                    scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 443,
                    kind: ServiceKind::Https,
                    scope: ShareScope::Group,
                },
            ],
            publish: false,
            replace: true,
            old_host_name: Some("Server-A".into()),
        })
        .await
        .unwrap();
    assert_eq!(s3.shares.len(), 3);
    assert!(!s3.shares.iter().any(|s| s.rules.ports[0].start == 22));
    assert_eq!(
        s3.shares.iter().find(|s| s.id == id_80).unwrap().name,
        "Web Gateway"
    );
    let port_8080 = s3
        .shares
        .iter()
        .find(|s| s.rules.ports[0].start == 8080)
        .unwrap();
    assert_eq!(port_8080.name, "Server-B");
    assert_eq!(port_8080.effective_kind(), ServiceKind::Https);
    // Since SSH was removed, host_os is cleared across remaining ports.
    assert!(s3.shares.iter().all(|s| s.host_os.is_none()));

    // Migrating host IP preserves existing share IDs and updates target IPv4.
    let next_ip = Ipv4Addr::new(198, 51, 100, 51);
    let s_migrated = core
        .execute(Command::SaveHost {
            follow_local: false,
            ip: next_ip,
            old_ip: Some(host_ip),
            name: "Server-B".into(),
            host_os: None,
            services: vec![
                HostServiceInput {
                    port: 80,
                    kind: ServiceKind::Http,
                    scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 8080,
                    kind: ServiceKind::Https,
                    scope: ShareScope::Group,
                },
                HostServiceInput {
                    port: 443,
                    kind: ServiceKind::Https,
                    scope: ShareScope::Group,
                },
            ],
            publish: false,
            replace: true,
            old_host_name: Some("Server-B".into()),
        })
        .await
        .unwrap();
    assert_eq!(s_migrated.shares.len(), 3);
    assert!(s_migrated.shares.iter().all(|s| s.single_ip() == Some(next_ip)));
    assert_eq!(
        s_migrated.shares.iter().find(|s| s.id == id_80).unwrap().name,
        "Web Gateway"
    );

    // RemoveMany removes the entire host atomically.
    let all_ids: Vec<String> = s_migrated.shares.iter().map(|s| s.id.clone()).collect();
    let s4 = core
        .execute(Command::RemoveMany { ids: all_ids })
        .await
        .unwrap();
    assert!(s4.shares.is_empty());

    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn conditional_status_poll_skips_unchanged_and_tracks_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), false).unwrap();

    let initial_bytes = crate::ipc::dispatch_bytes(&core, br#"{"op":"status","ui":true}"#).await;
    let initial: serde_json::Value = serde_json::from_slice(&initial_bytes).unwrap();
    let version = initial["data"]["version"].as_u64().unwrap();
    assert!(version > 0);
    assert!(version < 1 << 53);
    let generation = initial["data"]["network_generation"].as_u64().unwrap();

    // Matching version returns the static 18-byte unchanged sentinel.
    let poll_req = format!(r#"{{"op":"status","ui":true,"since":{version}}}"#);
    let unchanged = crate::ipc::dispatch_bytes(&core, poll_req.as_bytes()).await;
    assert_eq!(unchanged, br#"{"unchanged":true}"#);

    // Mutating state bumps version and returns full fresh status.
    core.report(Code::Offline);
    let updated_bytes = crate::ipc::dispatch_bytes(&core, poll_req.as_bytes()).await;
    let updated: serde_json::Value = serde_json::from_slice(&updated_bytes).unwrap();
    assert_eq!(updated["data"]["error"], "offline");
    let next_version = updated["data"]["version"].as_u64().unwrap();
    assert_ne!(next_version, version);
    assert_eq!(updated["data"]["network_generation"], generation);

    // Polling with the new version returns unchanged again.
    let next_req = format!(r#"{{"op":"status","ui":true,"since":{next_version}}}"#);
    assert_eq!(
        crate::ipc::dispatch_bytes(&core, next_req.as_bytes()).await,
        br#"{"unchanged":true}"#
    );

    core.stop();
    core.wait_stopped().await;

    // The attached UI must not get an unchanged sentinel from a new process.
    let restarted = Core::new(dir.path().to_path_buf(), Arc::new(LocalPlatform), false).unwrap();
    let status = restarted.poll_status(true, version).unwrap().unwrap();
    assert_ne!(status.network_generation, generation);
    restarted.stop();
    restarted.wait_stopped().await;
}

#[tokio::test]
async fn metric_jitter_preserves_sharing_while_topology_change_triggers_network_changed() {
    use crate::platform::Underlay;
    use std::sync::Mutex as StdMutex;

    struct SwitchingPlatform(StdMutex<Network>);
    impl Platform for SwitchingPlatform {
        fn network(&self) -> io::Result<Network> {
            Ok(self.0.lock().unwrap().clone())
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

    let initial = Network {
        marker: "gw:192.0.2.1".into(),
        addresses: vec![Ipv4Addr::new(192, 0, 2, 10)],
        routes: vec![
            Underlay {
                cidr: "0.0.0.0/0".parse().unwrap(),
                index: 11,
                metric: 35,
            },
            Underlay {
                cidr: "192.0.2.0/24".parse().unwrap(),
                index: 11,
                metric: 291,
            },
        ],
        dns: vec![],
        ..Network::default()
    };
    let platform = Arc::new(SwitchingPlatform(StdMutex::new(initial)));
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    let direct = direct::Direct::new(
        Identity::new().unwrap(),
        &*platform,
        core.quit.child_token(),
        false,
    )
    .unwrap();
    let link = Link::isolated(direct);
    let share_id = "0123456789abcdef0123456789abcdef".to_owned();
    let publication = Publication {
        follow_local: false,
        id: share_id.clone(),
        name: "Host".into(),
        rules: Rules::parse("192.0.2.10", "22").unwrap(),
        http: false,
        kind: Some(ServiceKind::Ssh),
        host_os: Some(HostOs::Windows),
        scope: ShareScope::Group,
    };
    {
        let mut state = core.state.lock().unwrap();
        state.link = Some(link.clone());
        state.sharing.insert(
            share_id.clone(),
            Sharing {
                publication,
                cancel: link.direct.cancel.child_token(),
            },
        );
    }

    // Dynamic metric change alone updates stored metrics without pausing shares or dropping the link.
    let initial_generation = core.status().network_generation;
    {
        let mut net = platform.0.lock().unwrap();
        net.routes[0].metric = 45;
        net.routes[1].metric = 301;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!core.refresh_network().await);
    assert_eq!(core.network().routes[0].metric, 45);
    assert_eq!(core.status().active, vec![share_id]);
    assert_eq!(core.status().network_generation, initial_generation);
    assert_eq!(core.status().error, None);
    assert!(!link.direct.cancel.is_cancelled());

    // A secondary path can be replaced without a visible offline interval.
    let version = core.status().version;
    core.paths_changed(&link);
    let after = core.poll_status(true, version).unwrap().unwrap();
    assert_ne!(after.network_generation, initial_generation);

    // Unrelated virtual tunnel routes and DNS updates refresh the snapshot without
    // pausing active shares or tearing down the direct link.
    {
        let mut net = platform.0.lock().unwrap();
        net.protected_routes = vec!["198.51.100.2/32".parse().unwrap()];
        net.dns = vec![Ipv4Addr::new(203, 0, 113, 53)];
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!core.refresh_network().await);
    assert_eq!(core.network().protected_routes.len(), 1);
    assert_eq!(core.network().dns, vec![Ipv4Addr::new(203, 0, 113, 53)]);
    assert_eq!(core.status().active.len(), 1);
    let after_soft = core.status().network_generation;
    assert_ne!(after_soft, after.network_generation);
    assert_eq!(core.status().error, None);
    assert!(!link.direct.cancel.is_cancelled());

    // A genuine gateway marker change still clears active shares and reports NetworkChanged.
    {
        let mut net = platform.0.lock().unwrap();
        net.marker = "gw:198.51.100.1".into();
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(core.refresh_network().await);
    assert!(core.status().active.is_empty());
    let current_generation = core.status().network_generation;
    assert_ne!(current_generation, after_soft);
    core.paths_changed(&link);
    assert_eq!(core.status().network_generation, current_generation);
    assert_eq!(core.status().error, Some(Code::NetworkChanged));
    assert!(link.direct.cancel.is_cancelled());

    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn route_worker_retries_transient_apply_failures_and_clears_conflict() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FlakyApplyPlatform {
        calls: AtomicUsize,
        fail_until: usize,
    }
    impl Platform for FlakyApplyPlatform {
        fn network(&self) -> io::Result<Network> {
            Ok(Network {
                marker: "test".into(),
                addresses: vec![Ipv4Addr::new(192, 0, 2, 10)],
                ..Network::default()
            })
        }
        fn protect(&self, _: &socket2::Socket, _: Option<Ipv4Addr>) -> io::Result<()> {
            Ok(())
        }
        fn apply(&self, tun: &Tun) -> io::Result<()> {
            if tun.address.is_some() {
                let n = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
                if n <= self.fail_until {
                    return Err(io::Error::other("transient adapter teardown race"));
                }
            }
            Ok(())
        }
        fn write_packet(&self, _: &[u8]) {}
        fn set_input(&self, _: tokio::sync::mpsc::Sender<Vec<u8>>) {}
    }

    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(FlakyApplyPlatform {
        calls: AtomicUsize::new(0),
        fail_until: 2,
    });
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    let direct = direct::Direct::new(
        Identity::new().unwrap(),
        &*platform,
        core.quit.child_token(),
        false,
    )
    .unwrap();
    let link = Link::isolated(direct);
    core.state.lock().unwrap().link = Some(link.clone());
    let view = View {
        peers: vec![],
        services: vec![Offering {
            owner: "peer".into(),
            member: "member".into(),
            device: None,
            device_os: None,
            service: Publication {
                follow_local: false,
                id: "0123456789abcdef0123456789abcdef".into(),
                name: "Site".into(),
                http: true,
                kind: Some(ServiceKind::Http),
                host_os: None,
                rules: Rules::parse("198.51.100.20", "80").unwrap(),
                scope: ShareScope::Group,
            },
        }],
        members: vec![],
    };
    core.update_view(&link, view);
    // Repeated change notifications with the same failing TUN config must not bypass backoff.
    tokio::time::sleep(Duration::from_millis(120)).await;
    core.changed();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(platform.calls.load(Ordering::Acquire), 1);

    // Wait up to 8s for retry loop (2s + 4s) to recover from 2 consecutive apply() failures.
    let mut saw_internal = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let st = core.status();
        if st.error == Some(Code::Internal) {
            saw_internal = true;
        }
        assert_ne!(st.error, Some(Code::Conflict));
        if st.routes_ready {
            assert!(saw_internal);
            assert_eq!(st.error, None);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "route_worker failed to recover: routes_ready={} error={:?} calls={}",
            st.routes_ready,
            st.error,
            platform.calls.load(Ordering::Acquire)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn mobile_reapplies_a_dead_tun_and_releases_it_when_offline() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Mobile {
        connected: AtomicBool,
        reader: AtomicBool,
        installs: AtomicUsize,
    }
    impl Platform for Mobile {
        fn network(&self) -> io::Result<Network> {
            if self.connected.load(Ordering::Acquire) {
                Ok(Network {
                    marker: "home".into(),
                    addresses: vec![Ipv4Addr::new(192, 0, 2, 20)],
                    ..Network::default()
                })
            } else {
                Ok(Network::default())
            }
        }
        fn keep_empty_tun(&self) -> bool {
            true
        }
        fn access_ready(&self) -> bool {
            self.reader.load(Ordering::Acquire)
        }
        fn protect(&self, _: &socket2::Socket, _: Option<Ipv4Addr>) -> io::Result<()> {
            Ok(())
        }
        fn apply(&self, tun: &Tun) -> io::Result<()> {
            let active = tun.address.is_some();
            if active {
                self.installs.fetch_add(1, Ordering::Release);
            }
            self.reader.store(active, Ordering::Release);
            Ok(())
        }
        fn write_packet(&self, _: &[u8]) {}
        fn set_input(&self, _: tokio::sync::mpsc::Sender<Vec<u8>>) {}
    }
    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(Mobile {
        connected: AtomicBool::new(true),
        reader: AtomicBool::new(false),
        installs: AtomicUsize::new(0),
    });
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), true).unwrap();
    core.state.lock().unwrap().wanted = true;
    core.changed();
    async fn wait_for(condition: impl Fn() -> bool) {
        timeout(Duration::from_secs(4), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
    }
    wait_for(|| platform.access_ready() && core.status().routes_ready).await;
    core.changed();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(platform.installs.load(Ordering::Acquire), 1);
    platform.reader.store(false, Ordering::Release);
    wait_for(|| platform.access_ready()).await;
    assert_eq!(platform.installs.load(Ordering::Acquire), 2);
    platform.connected.store(false, Ordering::Release);
    core.sample_network(true).await;
    wait_for(|| !platform.access_ready()).await;
    assert_eq!(core.routes.read().unwrap().tun, Tun::default());
    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn route_worker_holds_tun_briefly_during_reconnect_and_tears_down_on_stop_or_timeout() {
    use std::sync::Mutex as StdMutex;

    struct RecordingPlatform {
        applied: StdMutex<Vec<Tun>>,
        grace: Duration,
    }
    impl Platform for RecordingPlatform {
        fn tun_teardown_grace(&self) -> Duration {
            self.grace
        }
        fn network(&self) -> io::Result<Network> {
            Ok(Network {
                marker: "stable".into(),
                addresses: vec![Ipv4Addr::new(192, 0, 2, 10)],
                ..Network::default()
            })
        }
        fn protect(&self, _: &socket2::Socket, _: Option<Ipv4Addr>) -> io::Result<()> {
            Ok(())
        }
        fn apply(&self, tun: &Tun) -> io::Result<()> {
            self.applied.lock().unwrap().push(tun.clone());
            Ok(())
        }
        fn write_packet(&self, _: &[u8]) {}
        fn set_input(&self, _: tokio::sync::mpsc::Sender<Vec<u8>>) {}
    }

    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(RecordingPlatform {
        applied: StdMutex::new(Vec::new()),
        grace: Duration::from_millis(350),
    });
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    let direct = direct::Direct::new(
        Identity::new().unwrap(),
        &*platform,
        core.quit.child_token(),
        false,
    )
    .unwrap();
    let link = Link::isolated(direct);
    {
        let mut s = core.state.lock().unwrap();
        s.wanted = true;
        s.link = Some(link.clone());
    }
    let view = View {
        peers: vec![],
        services: vec![Offering {
            owner: "peer".into(),
            member: "member".into(),
            device: None,
            device_os: None,
            service: Publication {
                follow_local: false,
                id: "0123456789abcdef0123456789abcdef".into(),
                name: "Site".into(),
                http: true,
                kind: Some(ServiceKind::Http),
                host_os: None,
                rules: Rules::parse("198.51.100.30", "80").unwrap(),
                scope: ShareScope::Group,
            },
        }],
        members: vec![],
    };
    core.update_view(&link, view.clone());
    async fn wait_until(cond: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !cond() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    wait_until(|| {
        platform
            .applied
            .lock()
            .unwrap()
            .last()
            .is_some_and(|t| t.address.is_some() && !t.routes.is_empty())
    })
    .await;
    let tun_ip = platform.applied.lock().unwrap().last().unwrap().address;

    // A quick control reconnect must not replace the VPN or reconfigure the OS.
    let before = platform.applied.lock().unwrap().len();
    core.link_ended(&link, Some(Code::NotConnected));
    assert!(core.status().services.is_empty());
    assert!(!core.status().routes_ready);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(platform.applied.lock().unwrap().len(), before);

    // Reconnecting within the grace window reuses the exact adapter IP with zero teardown.
    {
        let mut s = core.state.lock().unwrap();
        s.link = Some(link.clone());
    }
    core.update_view(&link, view.clone());
    wait_until(|| core.status().routes_ready).await;
    assert_eq!(platform.applied.lock().unwrap().len(), before);
    assert_eq!(tun_ip, core.routes.read().unwrap().tun.address);
    assert!(
        platform
            .applied
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.address.is_some()),
        "adapter should not have been torn down during brief reconnect"
    );

    // Staying empty past the grace window tears down the adapter cleanly.
    core.link_ended(&link, Some(Code::NotConnected));
    wait_until(|| {
        platform
            .applied
            .lock()
            .unwrap()
            .last()
            .is_some_and(|t| t.address.is_none() && t.routes.is_empty())
    })
    .await;

    // Explicit Stop tears down the adapter immediately without waiting for grace.
    {
        let mut s = core.state.lock().unwrap();
        s.link = Some(link.clone());
    }
    core.update_view(&link, view);
    wait_until(|| {
        platform
            .applied
            .lock()
            .unwrap()
            .last()
            .is_some_and(|t| t.address == tun_ip && !t.routes.is_empty())
    })
    .await;
    let started = tokio::time::Instant::now();
    core.execute(Command::Stop).await.unwrap();
    wait_until(|| {
        platform
            .applied
            .lock()
            .unwrap()
            .last()
            .is_some_and(|t| t.address.is_none())
    })
    .await;
    assert!(started.elapsed() < Duration::from_millis(250));

    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn grant_enforces_share_scope_and_fails_closed_for_empty_peer_member() {
    use crate::direct::Allowed;
    use tokio_util::sync::CancellationToken;

    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(LocalPlatform);
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    let owner = Identity::new().unwrap();
    let server =
        direct::Direct::new(owner, &*platform, core.quit.child_token(), false).unwrap();
    server.renew(vec![]);
    let mut link_val = Link::isolated(server.clone());
    Arc::get_mut(&mut link_val).unwrap().member = "alice".into();
    let link = link_val;

    let svc_id = "0123456789abcdef0123456789abcdef".to_owned();
    let request = Open {
        service: svc_id.clone(),
        target: "198.51.100.10:80".parse().unwrap(),
    };
    let set_scope = |scope: ShareScope| {
        let mut state = core.state.lock().unwrap();
        state.link = Some(link.clone());
        state.sharing.insert(
            svc_id.clone(),
            Sharing {
                publication: Publication {
                    follow_local: false,
                    id: svc_id.clone(),
                    name: "Site".into(),
                    rules: Rules::parse("198.51.100.10", "80").unwrap(),
                    http: true,
                    kind: Some(ServiceKind::Http),
                    host_os: None,
                    scope,
                },
                cancel: server.cancel.child_token(),
            },
        );
    };
    let peer = |member: &str| Allowed {
        certificate: Arc::from([1]),
        cancel: CancellationToken::new(),
        generation: 1,
        member: member.into(),
    };

    // Group allows everyone including legacy peer without member.
    set_scope(ShareScope::Group);
    assert!(core.grant(&link, &peer("alice"), &request).is_ok());
    assert!(core.grant(&link, &peer("bob"), &request).is_ok());
    assert!(core.grant(&link, &peer(""), &request).is_ok());

    // SelfOnly allows owner only, denies others and empty peer.member.
    set_scope(ShareScope::SelfOnly);
    assert!(core.grant(&link, &peer("alice"), &request).is_ok());
    assert_eq!(
        core.grant(&link, &peer("bob"), &request).err(),
        Some(Code::Unauthorized)
    );
    assert_eq!(
        core.grant(&link, &peer(""), &request).err(),
        Some(Code::Unauthorized)
    );

    // Members allows owner and listed members only, denies others and empty peer.member.
    set_scope(ShareScope::Members {
        members: vec!["bob".into()],
    });
    assert!(core.grant(&link, &peer("alice"), &request).is_ok());
    assert!(core.grant(&link, &peer("bob"), &request).is_ok());
    assert_eq!(
        core.grant(&link, &peer("carol"), &request).err(),
        Some(Code::Unauthorized)
    );
    assert_eq!(
        core.grant(&link, &peer(""), &request).err(),
        Some(Code::Unauthorized)
    );

    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn legacy_directory_cannot_publish_or_back_up_restricted_shares() {
    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(LocalPlatform);
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    let identity = Identity::new().unwrap();
    let direct =
        direct::Direct::new(identity.clone(), &*platform, core.quit.child_token(), false).unwrap();
    let link = Link::isolated(direct);
    let mut me = Peer {
        id: link.id.clone(),
        certificate: identity.cert,
        generation: 1,
        member: String::new(),
    };
    link.direct.renew(vec![me.clone()]);
    let id = "0123456789abcdef0123456789abcdef".to_owned();
    let service = Publication {
        id: id.clone(),
        name: "Site".into(),
        rules: Rules::parse("192.0.2.10", "80").unwrap(),
        follow_local: false,
        http: true,
        kind: None,
        host_os: None,
        scope: ShareScope::Group,
    };
    let cancel = link.direct.cancel.child_token();
    {
        let mut state = core.state.lock().unwrap();
        state.link = Some(link.clone());
        state.local.session = Some(Login {
            member: link.member.clone(),
            token: "t".repeat(64),
        });
        state.local.shares_mut().unwrap().push(service.clone());
        state.sharing.insert(
            id.clone(),
            Sharing {
                publication: service,
                cancel: cancel.clone(),
            },
        );
    }
    assert_eq!(
        core.execute(Command::SetScope {
            ids: vec![id.clone()],
            scope: ShareScope::SelfOnly,
        })
        .await
        .err(),
        Some(Code::ScopeUnsupported)
    );
    assert!(cancel.is_cancelled());
    assert!(core.status().active.is_empty());
    let shares = Local::load(dir.path()).unwrap().shares().to_vec();
    assert_eq!(shares[0].scope, ShareScope::SelfOnly);
    let enable = || Command::Share {
        id: id.clone(),
        enabled: true,
    };
    assert_eq!(
        core.execute(enable()).await.err(),
        Some(Code::ScopeUnsupported)
    );
    let profile = fesen_proto::DeviceProfile {
        machine_id: "mac".into(),
        name: "Mac".into(),
        os: fesen_proto::DeviceOs::Macos,
        shares,
        forwards: vec![],
        updated_at: 0,
    };
    assert_eq!(
        link.call(fesen_proto::Call::SaveProfile { profile }).await,
        Err(Code::ScopeUnsupported)
    );
    // With an authenticated account in the directory, publishing reaches the
    // transport (the isolated link has no control worker).
    me.member.clone_from(&link.member);
    link.direct.renew(vec![me]);
    assert_eq!(core.execute(enable()).await.err(), Some(Code::NotConnected));
    core.stop();
    core.wait_stopped().await;
}

#[tokio::test]
async fn preferences_save_set_scope_and_view_members_behave_consistently() {
    use crate::traffic::{FlowKind, FlowSpec};
    use tokio_util::sync::CancellationToken;

    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(LocalPlatform);
    let core = Core::new(dir.path().to_path_buf(), platform.clone(), false).unwrap();
    core.state.lock().unwrap().local.session = Some(Login {
        member: "alice".into(),
        token: "t".repeat(64),
    });

    // Default preference is Group; SelfOnly persists; Members is rejected.
    assert_eq!(core.status().default_scope, ShareScope::Group);
    assert_eq!(
        core.execute(Command::SetPreferences {
            auto_connect: None,
            auto_share: None,
            cloud_backup: None,
            default_scope: Some(ShareScope::Members {
                members: vec!["bob".into()],
            }),
        })
        .await
        .err(),
        Some(Code::Invalid)
    );
    let st = core
        .execute(Command::SetPreferences {
            auto_connect: None,
            auto_share: None,
            cloud_backup: None,
            default_scope: Some(ShareScope::SelfOnly),
        })
        .await
        .unwrap();
    assert_eq!(st.default_scope, ShareScope::SelfOnly);
    assert_eq!(Local::load(dir.path()).unwrap().default_scope(), ShareScope::SelfOnly);

    // Save rejects owner-only Members scope and normalizes owner out of Members.
    assert_eq!(
        core.execute(Command::Save {
            id: None,
            follow_local: false,
            name: "Invalid".into(),
            ips: "198.51.100.10".into(),
            ports: "80".into(),
            http: true,
            kind: None,
            host_os: None,
            scope: ShareScope::Members {
                members: vec!["alice".into()],
            },
            republish: false,
        })
        .await
        .err(),
        Some(Code::Invalid)
    );
    let saved = core
        .execute(Command::Save {
            id: None,
            follow_local: false,
            name: "Scoped".into(),
            ips: "198.51.100.10".into(),
            ports: "80".into(),
            http: true,
            kind: None,
            host_os: None,
            scope: ShareScope::Members {
                members: vec!["carol".into(), "alice".into(), "bob".into(), "bob".into()],
            },
            republish: false,
        })
        .await
        .unwrap();
    let share_id = saved.shares[0].id.clone();
    assert_eq!(
        saved.shares[0].scope,
        ShareScope::Members {
            members: vec!["bob".into(), "carol".into()],
        }
    );

    // SetScope rejects empty ids, unknown id, and invalid scope.
    assert_eq!(
        core.execute(Command::SetScope {
            ids: vec![],
            scope: ShareScope::SelfOnly,
        })
        .await
        .err(),
        Some(Code::Invalid)
    );
    assert_eq!(
        core.execute(Command::SetScope {
            ids: vec!["0123456789abcdef0123456789abcdef".into()],
            scope: ShareScope::SelfOnly,
        })
        .await
        .err(),
        Some(Code::Invalid)
    );
    assert_eq!(
        core.execute(Command::SetScope {
            ids: vec![share_id.clone()],
            scope: ShareScope::Members {
                members: vec!["alice".into()],
            },
        })
        .await
        .err(),
        Some(Code::Invalid)
    );

    // Active share SetScope narrows in-memory scope and drops unauthorized flows immediately,
    // and unpublishes locally when Call::Publish fails (no active control worker on isolated link).
    let alice_cancel = CancellationToken::new();
    let bob_cancel = CancellationToken::new();
    let _g_alice = core.traffic.register(FlowSpec {
        kind: FlowKind::InboundLocal,
        service: share_id.clone(),
        peer_id: "p-alice".into(),
        peer_member: "alice".into(),
        src_port: None,
        target: "198.51.100.10:80".parse().unwrap(),
        local_port: None,
        cancel: alice_cancel.clone(),
    });
    let _g_bob = core.traffic.register(FlowSpec {
        kind: FlowKind::InboundLan,
        service: share_id.clone(),
        peer_id: "p-bob".into(),
        peer_member: "bob".into(),
        src_port: None,
        target: "198.51.100.10:80".parse().unwrap(),
        local_port: None,
        cancel: bob_cancel.clone(),
    });
    let direct = direct::Direct::new(
        Identity::new().unwrap(),
        &*platform,
        core.quit.child_token(),
        false,
    )
    .unwrap();
    let link = Link::isolated(direct);
    {
        let mut state = core.state.lock().unwrap();
        state.link = Some(link.clone());
        state.sharing.insert(
            share_id.clone(),
            Sharing {
                publication: saved.shares[0].clone(),
                cancel: link.direct.cancel.child_token(),
            },
        );
    }
    let err = core
        .execute(Command::SetScope {
            ids: vec![share_id.clone()],
            scope: ShareScope::SelfOnly,
        })
        .await
        .err();
    assert_eq!(err, Some(Code::NotConnected));
    assert!(!alice_cancel.is_cancelled());
    assert!(bob_cancel.is_cancelled());
    let reloaded = Local::load(dir.path()).unwrap();
    assert_eq!(reloaded.shares()[0].scope, ShareScope::SelfOnly);
    assert!(core.status().active.is_empty());

    // View.members propagates to Status.members and clears on link_ended.
    core.update_view(
        &link,
        View {
            peers: vec![],
            services: vec![],
            members: vec![MemberSummary {
                name: "bob".into(),
                online: true,
            }],
        },
    );
    assert_eq!(
        core.status().members,
        vec![MemberSummary {
            name: "bob".into(),
            online: true,
        }]
    );
    core.link_ended(&link, Some(Code::NotConnected));
    assert!(core.status().members.is_empty());

    core.stop();
    core.wait_stopped().await;
}

#[test]
fn scope_peer_and_view_serde_wire_format_and_defaults() {
    assert_eq!(
        serde_json::to_string(&ShareScope::Group).unwrap(),
        r#"{"mode":"group"}"#
    );
    assert_eq!(
        serde_json::to_string(&ShareScope::SelfOnly).unwrap(),
        r#"{"mode":"self"}"#
    );
    let members_scope = ShareScope::Members {
        members: vec!["alice".into(), "bob".into()],
    };
    let members_json = serde_json::to_string(&members_scope).unwrap();
    assert_eq!(
        members_json,
        r#"{"mode":"members","members":["alice","bob"]}"#
    );
    assert_eq!(
        serde_json::from_str::<ShareScope>(r#"{"mode":"group"}"#).unwrap(),
        ShareScope::Group
    );
    assert_eq!(
        serde_json::from_str::<ShareScope>(r#"{"mode":"self"}"#).unwrap(),
        ShareScope::SelfOnly
    );
    assert_eq!(
        serde_json::from_str::<ShareScope>(&members_json).unwrap(),
        members_scope
    );

    let legacy_pub: Publication = serde_json::from_str(
        r#"{"id":"0123456789abcdef0123456789abcdef","name":"svc","rules":{"ips":[{"start":"198.51.100.10","end":"198.51.100.10"}],"ports":[{"start":80,"end":80}]},"http":false}"#,
    )
    .unwrap();
    assert_eq!(legacy_pub.scope, ShareScope::Group);
    assert!(!serde_json::to_string(&legacy_pub).unwrap().contains("\"scope\""));

    let mut scoped_pub = legacy_pub;
    scoped_pub.scope = ShareScope::SelfOnly;
    let scoped_json = serde_json::to_string(&scoped_pub).unwrap();
    assert!(scoped_json.contains(r#""scope":{"mode":"self"}"#));
    assert_eq!(
        serde_json::from_str::<Publication>(&scoped_json).unwrap(),
        scoped_pub
    );

    let legacy_peer: Peer = serde_json::from_str(r#"{"id":"p1","certificate":[1,2,3]}"#).unwrap();
    assert_eq!(legacy_peer.member, "");
    assert!(!serde_json::to_string(&legacy_peer).unwrap().contains("\"member\""));
    let peer_with_member = Peer {
        id: "p2".into(),
        certificate: vec![4],
        generation: 2,
        member: "alice".into(),
    };
    let peer_json = serde_json::to_string(&peer_with_member).unwrap();
    assert!(peer_json.contains(r#""member":"alice""#));
    assert_eq!(serde_json::from_str::<Peer>(&peer_json).unwrap(), peer_with_member);

    let legacy_view: View = serde_json::from_str(r#"{"peers":[],"services":[]}"#).unwrap();
    assert!(legacy_view.members.is_empty());
    assert!(!serde_json::to_string(&legacy_view).unwrap().contains("\"members\""));

    let offline = MemberSummary {
        name: "bob".into(),
        online: false,
    };
    assert_eq!(serde_json::to_string(&offline).unwrap(), r#"{"name":"bob"}"#);
    let view = View {
        peers: vec![peer_with_member],
        services: vec![],
        members: vec![
            MemberSummary {
                name: "alice".into(),
                online: true,
            },
            offline,
        ],
    };
    let view_json = serde_json::to_string(&view).unwrap();
    assert!(view_json.contains(r#""members":[{"name":"alice","online":true},{"name":"bob"}]"#));
    assert_eq!(serde_json::from_str::<View>(&view_json).unwrap(), view);
}
