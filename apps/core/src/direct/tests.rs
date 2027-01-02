use super::*;
use tokio::time::Instant;

struct DualPath;

impl Platform for DualPath {
    fn network(&self) -> io::Result<platform::Network> {
        Ok(platform::Network::default())
    }
    fn protect(&self, _: &socket2::Socket, _: Option<Ipv4Addr>) -> io::Result<()> {
        Ok(())
    }
    fn alternate_udp(&self) -> Option<(UdpSocket, Vec<Ipv4Addr>)> {
        Some((
            platform::datagram(|_| Ok(())).ok()?,
            self.alternate_identity()?.1,
        ))
    }
    fn alternate_identity(&self) -> Option<(String, Vec<Ipv4Addr>)> {
        Some(("cellular".into(), vec![Ipv4Addr::new(192, 0, 2, 9)]))
    }
    fn ipv6_udp(&self) -> Option<(UdpSocket, Vec<std::net::Ipv6Addr>)> {
        Some((
            platform::datagram6(|_| Ok(())).ok()?,
            vec!["2001:db8::1".parse().unwrap()],
        ))
    }
    fn apply(&self, _: &platform::Tun) -> io::Result<()> {
        Ok(())
    }
    fn write_packet(&self, _: &[u8]) {}
    fn set_input(&self, _: tokio::sync::mpsc::Sender<Vec<u8>>) {}
}

#[tokio::test]
async fn stun_reply_from_only_the_second_socket_is_not_assigned_to_the_primary() {
    let direct = Direct::new(
        Identity::new().unwrap(),
        &DualPath,
        CancellationToken::new(),
        true,
    )
    .unwrap();
    let server = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = server.local_addr().unwrap().to_string();
    let answer = async {
        let mut packet = [0; 32];
        loop {
            let (len, peer) = server.recv_from(&mut packet).await.unwrap();
            assert_eq!(len, 20);
            if peer.port() != direct.local_port() {
                packet[0] = 1;
                packet[3] = 12;
                packet[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0x10, 0, 192, 0, 2, 2]);
                server.send_to(&packet, peer).await.unwrap();
                break;
            }
        }
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(direct.discover(&DualPath, &endpoint, |_| {}), answer)
    })
    .await
    .unwrap();
    assert_eq!(result.primary, None);
    assert_eq!(result.alternate, Some("192.0.2.2:4096".parse().unwrap()));
    assert_eq!(result.issue.as_deref(), Some("primary_no_reply"));
    direct.close();
}

#[tokio::test]
async fn each_stun_path_retries_independently_and_publishes_the_first_success_early() {
    let direct = Direct::new(
        Identity::new().unwrap(),
        &DualPath,
        CancellationToken::new(),
        true,
    )
    .unwrap();
    let first = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let second = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let servers = [&first, &second].map(|s| {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, s.local_addr().unwrap().port())
    });
    let primary = Some("192.0.2.1:4096".parse().unwrap());
    let alternate = Some("192.0.2.2:4096".parse().unwrap());
    let (tx, rx) = tokio::sync::oneshot::channel();
    let discovery = direct.discover_servers(&servers, true, |partial| {
        assert!(tx.send(partial).is_ok());
    });
    let answer = async {
        let mut packet = [0; 32];
        loop {
            let (_, peer) = first.recv_from(&mut packet).await.unwrap();
            if peer.port() == direct.local_port() {
                packet[0] = 1;
                packet[3] = 12;
                packet[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0x10, 0, 192, 0, 2, 1]);
                first.send_to(&packet, peer).await.unwrap();
                break;
            }
        }
        let partial = rx.await.unwrap();
        assert_eq!((partial.primary, partial.alternate), (primary, None));
        let (_, peer) = second.recv_from(&mut packet).await.unwrap();
        assert_ne!(peer.port(), direct.local_port());
        packet[0] = 1;
        packet[3] = 12;
        packet[31] = 2;
        second.send_to(&packet, peer).await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(discovery, answer)
    })
    .await
    .unwrap();
    assert_eq!((result.primary, result.alternate), (primary, alternate));
    assert_eq!(result.issue, None);
    direct.close();
}

#[tokio::test]
async fn primary_only_discovery_skips_alternate_socket_and_reports_no_issue() {
    let direct = Direct::new(
        Identity::new().unwrap(),
        &DualPath,
        CancellationToken::new(),
        true,
    )
    .unwrap();
    let server = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let servers = [SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        server.local_addr().unwrap().port(),
    )];
    let primary = Some("192.0.2.1:4096".parse().unwrap());
    let mut partial_seen = false;
    let discovery = direct.discover_servers(&servers, false, |_| {
        partial_seen = true;
    });
    let answer = async {
        let mut packet = [0; 32];
        let (_, peer) = server.recv_from(&mut packet).await.unwrap();
        assert_eq!(peer.port(), direct.local_port());
        packet[0] = 1;
        packet[3] = 12;
        packet[20..].copy_from_slice(&[0, 1, 0, 8, 0, 1, 0x10, 0, 192, 0, 2, 1]);
        server.send_to(&packet, peer).await.unwrap();
        assert!(timeout(Duration::from_millis(120), server.recv_from(&mut packet))
            .await
            .is_err());
    };
    let (result, ()) = timeout(Duration::from_secs(3), async {
        tokio::join!(discovery, answer)
    })
    .await
    .unwrap();
    assert!(!partial_seen);
    assert_eq!((result.primary, result.alternate), (primary, None));
    assert_eq!(result.issue, None);
    direct.close();
}

#[tokio::test]
async fn alternate_candidates_advertise_and_accept_on_their_own_socket() {
    let origin = Identity::new().unwrap();
    let target = Identity::new().unwrap();
    let sender = Direct::new(origin.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    let receiver = Direct::new(target.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    receiver.renew(vec![Peer {
        id: "sender".into(),
        certificate: origin.cert,
        generation: 0,
        member: String::new(),
    }]);
    sender.renew(vec![Peer {
        id: "receiver".into(),
        certificate: target.cert,
        generation: 0,
        member: String::new(),
    }]);
    let candidates = receiver.candidates(vec![Ipv4Addr::new(198, 51, 100, 1)]);
    assert_eq!(candidates.len(), 2);
    assert_ne!(candidates[0].port(), candidates[1].port());
    assert_eq!(*candidates[1].ip(), Ipv4Addr::new(192, 0, 2, 9));
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, candidates[1].port());
    let accepting = async {
        let connection = receiver.accept().await.unwrap().await.unwrap();
        assert!(receiver.identify(&connection).is_some());
        connection
    };
    let dialing = sender.connect("receiver", || async { Ok(vec![address.into()]) });
    let (outgoing, _) = timeout(Duration::from_secs(5), async {
        tokio::join!(dialing, accepting)
    })
    .await
    .unwrap();
    assert_eq!(
        outgoing.unwrap().0.remote_address(),
        SocketAddr::V4(address)
    );
    sender.close();
    receiver.close();
}

#[tokio::test]
async fn failed_handshake_retries_once_with_fresh_candidates_without_stun() {
    let a = Identity::new().unwrap();
    let b = Identity::new().unwrap();
    let sender = Direct::new(a.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    let receiver = Direct::new(b.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    receiver.renew(vec![Peer {
        id: "phone".into(),
        certificate: a.cert,
        generation: 1,
        member: String::new(),
    }]);
    sender.renew(vec![Peer {
        id: "mac".into(),
        certificate: b.cert,
        generation: 1,
        member: String::new(),
    }]);
    let destination = SocketAddr::from((Ipv4Addr::LOCALHOST, receiver.local_port()));
    let mut attempts = 0;
    let dialing = sender.connect("mac", || {
        attempts += 1;
        // No racer can start for the first list. The listener only becomes
        // reachable after the second exchange with the signal service.
        let candidates = if attempts == 1 {
            vec![]
        } else {
            vec![destination]
        };
        async move { Ok(candidates) }
    });
    let (connected, incoming) = timeout(Duration::from_secs(4), async {
        tokio::join!(dialing, async {
            receiver.accept().await.unwrap().await.unwrap()
        })
    })
    .await
    .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(connected.unwrap().0.remote_address(), destination);
    assert!(receiver.identify(&incoming).is_some());
    sender.close();
    receiver.close();
}

#[tokio::test]
async fn ipv6_transport_authenticates_and_carries_an_ipv4_target() {
    let caller = Identity::new().unwrap();
    let publisher = Identity::new().unwrap();
    let sender = Direct::new(caller.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    let receiver = Direct::new(
        publisher.clone(),
        &DualPath,
        CancellationToken::new(),
        false,
    )
    .unwrap();
    sender.renew(vec![Peer {
        id: "publisher".into(),
        certificate: publisher.cert,
        generation: 0,
        member: String::new(),
    }]);
    receiver.renew(vec![Peer {
        id: "caller".into(),
        certificate: caller.cert,
        generation: 0,
        member: String::new(),
    }]);
    let advertised = receiver.candidates6();
    assert_eq!(advertised.len(), 1);
    assert_eq!(advertised[0].ip().to_string(), "2001:db8::1");
    let loopback = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, advertised[0].port()));
    let target = "198.51.100.10:8080".parse().unwrap();
    let publisher = async {
        let conn = receiver.accept().await.unwrap().await.unwrap();
        assert!(receiver.identify(&conn).is_some());
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert_eq!(frame_in::<Open>(&mut rx).await.unwrap().target, target);
        frame_out(&mut tx, &Option::<Code>::None).await.unwrap();
        tx.finish().unwrap();
        tx.stopped().await.unwrap();
    };
    let caller = async {
        let (conn, _) = sender
            .connect("publisher", || async { Ok(vec![loopback]) })
            .await
            .unwrap();
        assert_eq!(conn.remote_address(), loopback);
        let (_, mut rx) = open(
            &conn,
            &Open {
                service: "test".into(),
                target,
            },
        )
        .await
        .unwrap();
        assert_eq!(rx.read(&mut [0]).await.unwrap(), None);
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(publisher, caller)
    })
    .await
    .unwrap();
    sender.close();
    receiver.close();
}

#[test]
fn expired_roster_cannot_authorize_new_traffic() {
    let membership = Membership::default();
    let cert = vec![1, 2, 3];
    membership.renew(vec![Peer {
        id: "member".into(),
        certificate: cert.clone(),
        generation: 0,
        member: String::new(),
    }]);
    let allowed = membership.certificate(&cert).unwrap();
    membership.expire_now();
    assert!(membership.certificate(&cert).is_none());
    assert!(membership.peer("member").is_none());
    membership.invalidate();
    assert!(allowed.cancel.is_cancelled());
}

#[test]
fn peer_session_generation_invalidates_the_previous_membership() {
    let membership = Membership::default();
    let cert = vec![1, 2, 3];
    assert!(membership
        .renew(vec![Peer {
            id: "member".into(),
            certificate: cert.clone(),
            generation: 1,
        member: String::new(),
        }])
        .is_empty());
    let previous = membership.peer("member").unwrap();

    let changed = membership.renew(vec![Peer {
        id: "member".into(),
        certificate: cert.clone(),
        generation: 2,
        member: String::new(),
    }]);
    assert_eq!(changed, vec!["member"]);
    assert!(previous.cancel.is_cancelled());
    let gen2 = membership.peer("member").unwrap();
    assert_eq!(gen2.generation, 2);

    let member_changed = membership.renew(vec![Peer {
        id: "member".into(),
        certificate: cert,
        generation: 2,
        member: "bob".into(),
    }]);
    assert_eq!(member_changed, vec!["member"]);
    assert!(gen2.cancel.is_cancelled());
    assert_eq!(membership.peer("member").unwrap().member, "bob");
}

#[tokio::test]
async fn quic_bulk_stream_throughput_and_o1_membership_lookup() {
    let sender_id = Identity::new().unwrap();
    let receiver_id = Identity::new().unwrap();
    let sender = Direct::new(sender_id.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    let receiver =
        Direct::new(receiver_id.clone(), &DualPath, CancellationToken::new(), false).unwrap();

    let mut peers = Vec::with_capacity(128);
    peers.push(Peer {
        id: "sender".into(),
        certificate: sender_id.cert.clone(),
        generation: 0,
        member: String::new(),
    });
    for i in 1..128u16 {
        let mut fake = vec![0u8; 128];
        fake[0..2].copy_from_slice(&i.to_be_bytes());
        peers.push(Peer {
            id: format!("peer-{i}"),
            certificate: fake,
            generation: 0,
        member: String::new(),
        });
    }
    receiver.renew(peers);
    sender.renew(vec![Peer {
        id: "receiver".into(),
        certificate: receiver_id.cert,
        generation: 0,
        member: String::new(),
    }]);
    assert!(receiver.membership.certificate(&sender_id.cert).is_some());

    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, receiver.local_port());
    const TOTAL: usize = 8 * 1024 * 1024;
    const CHUNK: usize = 64 * 1024;

    let server_task = tokio::spawn({
        let receiver = receiver.clone();
        async move {
            let conn = receiver.accept().await.unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let _open: Open = frame_in(&mut rx).await.unwrap();
            frame_out(&mut tx, &Option::<Code>::None).await.unwrap();
            let payload = vec![0x5au8; CHUNK];
            let mut sent = 0;
            while sent < TOTAL {
                tx.write_all(&payload).await.unwrap();
                sent += CHUNK;
            }
            tx.finish().unwrap();
            let _ = tx.stopped().await;
        }
    });

    let (conn, _) = sender
        .connect("receiver", || async { Ok(vec![address.into()]) })
        .await
        .unwrap();
    let started = Instant::now();
    let (_, mut rx) = open(
        &conn,
        &Open {
            service: "bench".into(),
            target: "198.51.100.10:80".parse().unwrap(),
        },
    )
    .await
    .unwrap();
    let mut buf = vec![0u8; CHUNK];
    let mut received = 0;
    while let Some(n) = rx.read(&mut buf).await.unwrap() {
        received += n;
    }
    let elapsed = started.elapsed();
    server_task.await.unwrap();
    assert_eq!(received, TOTAL);
    let mbps = (TOTAL as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64();
    eprintln!("QUIC loopback 8 MiB transfer: {elapsed:?} ({mbps:.1} MiB/s)");
    sender.close();
    receiver.close();
}

#[tokio::test]
async fn auxiliary_path_close_and_drop_connection_keep_primary_alive() {
    struct PrimaryAndIpv6;
    impl Platform for PrimaryAndIpv6 {
        fn network(&self) -> io::Result<platform::Network> {
            Ok(platform::Network::default())
        }
        fn protect(&self, _: &socket2::Socket, _: Option<Ipv4Addr>) -> io::Result<()> {
            Ok(())
        }
        fn ipv6_udp(&self) -> Option<(UdpSocket, Vec<std::net::Ipv6Addr>)> {
            Some((
                platform::datagram6(|_| Ok(())).ok()?,
                vec!["2001:db8::1".parse().unwrap()],
            ))
        }
        fn apply(&self, _: &platform::Tun) -> io::Result<()> {
            Ok(())
        }
        fn write_packet(&self, _: &[u8]) {}
        fn set_input(&self, _: tokio::sync::mpsc::Sender<Vec<u8>>) {}
    }

    let origin = Identity::new().unwrap();
    let target = Identity::new().unwrap();
    let sender =
        Direct::new(origin.clone(), &PrimaryAndIpv6, CancellationToken::new(), false).unwrap();
    let dual = Direct::new(origin.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    assert!(!dual.refresh_alternate(&DualPath));
    assert!(dual.refresh_alternate(&PrimaryAndIpv6));
    assert!(!dual.refresh_alternate(&PrimaryAndIpv6));
    assert!(dual.candidates(Vec::new()).is_empty());
    assert_eq!(dual.paths().count(), 2);
    assert!(dual.refresh_alternate(&DualPath));
    assert_eq!(dual.candidates(Vec::new()).len(), 1);
    assert_eq!(dual.paths().count(), 3);
    dual.close();
    let receiver =
        Direct::new(target.clone(), &PrimaryAndIpv6, CancellationToken::new(), false).unwrap();
    receiver.renew(vec![Peer {
        id: "sender".into(),
        certificate: origin.cert,
        generation: 0,
        member: String::new(),
    }]);
    sender.renew(vec![Peer {
        id: "receiver".into(),
        certificate: target.cert,
        generation: 0,
        member: String::new(),
    }]);

    let updated = receiver.refresh_ipv6(vec!["2001:db8::42".parse().unwrap()]);
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].ip().to_string(), "2001:db8::42");
    assert_eq!(receiver.candidates6(), updated);

    if let Some((v6_path, _)) = &receiver.ipv6 {
        v6_path.endpoint.close(0u32.into(), b"v6 rotated");
    }

    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, receiver.local_port());
    let ((conn1, _), inc1) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            async {
                sender
                    .connect("receiver", || async { Ok(vec![address.into()]) })
                    .await
                    .unwrap()
            },
            async { receiver.accept().await.unwrap().await.unwrap() }
        )
    })
    .await
    .unwrap();
    assert!(receiver.identify(&inc1).is_some());

    sender.drop_connection("receiver", &conn1);
    let ((conn2, _), inc2) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            async {
                sender
                    .connect("receiver", || async { Ok(vec![address.into()]) })
                    .await
                    .unwrap()
            },
            async { receiver.accept().await.unwrap().await.unwrap() }
        )
    })
    .await
    .unwrap();
    assert_ne!(conn1.stable_id(), conn2.stable_id());
    assert!(receiver.identify(&inc2).is_some());

    // evict_stale_peer only evicts when the active remote address differs from the cached connection.
    sender.evict_stale_peer("receiver", conn2.remote_address());
    let (conn2_reused, _) = sender
        .connect("receiver", || async { Ok(vec![address.into()]) })
        .await
        .unwrap();
    assert_eq!(conn2.stable_id(), conn2_reused.stable_id());
    sender.evict_stale_peer("receiver", "192.0.2.99:9999".parse().unwrap());

    // Reflexive punch learning: even if advertised candidate is unroutable (192.0.2.1:9),
    // receiving `fesen-hole/1` from receiver's real source address lets sender dial and verify cert.
    let unroutable: SocketAddr = "192.0.2.1:9".parse().unwrap();
    let sender_addr: SocketAddr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, sender.local_port()).into();
    let ((conn3, _), inc3) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            async {
                sender
                    .connect("receiver", || async {
                        let r = receiver.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            r.punch(&[sender_addr], r.membership.peer("sender").unwrap().cancel);
                        });
                        Ok(vec![unroutable])
                    })
                    .await
                    .unwrap()
            },
            async { receiver.accept().await.unwrap().await.unwrap() }
        )
    })
    .await
    .unwrap();
    assert_ne!(conn2.stable_id(), conn3.stable_id());
    assert!(receiver.identify(&inc3).is_some());

    sender.close();
    receiver.close();
}

#[tokio::test]
async fn idle_quic_connections_are_reaped_only_when_no_active_streams() {
    let origin = Identity::new().unwrap();
    let target = Identity::new().unwrap();
    let sender = Direct::new(origin.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    let receiver = Direct::new(target.clone(), &DualPath, CancellationToken::new(), false).unwrap();
    receiver.renew(vec![Peer {
        id: "sender".into(),
        certificate: origin.cert,
        generation: 0,
        member: String::new(),
    }]);
    sender.renew(vec![Peer {
        id: "receiver".into(),
        certificate: target.cert,
        generation: 0,
        member: String::new(),
    }]);

    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, receiver.local_port());
    let ((conn, _), _inc) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            async {
                sender
                    .connect("receiver", || async { Ok(vec![address.into()]) })
                    .await
                    .unwrap()
            },
            async { receiver.accept().await.unwrap().await.unwrap() }
        )
    })
    .await
    .unwrap();

    // While a stream guard is held, even a zero idle timeout must not close the connection.
    let guard = sender.track_stream("receiver", &conn);
    assert!(guard.is_some());
    assert!(sender.prune_idle(Duration::ZERO).is_none());
    assert!(conn.close_reason().is_none());

    // After the stream finishes, a future timeout schedules a wake without closing early.
    drop(guard);
    assert!(sender.prune_idle(Duration::from_secs(60)).is_some());
    assert!(conn.close_reason().is_none());

    // Once the idle duration elapses, the cached connection is closed and evicted.
    assert!(sender.prune_idle(Duration::ZERO).is_none());
    assert!(conn.close_reason().is_some());

    sender.close();
    receiver.close();
}
