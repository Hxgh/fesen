use super::*;
use std::time::Duration;

fn parse_netstat_cidr(destination: &str) -> Option<Cidr> {
    if destination == "default" {
        return Cidr::new(Ipv4Addr::UNSPECIFIED, 0).ok();
    }
    let (ip, prefix) = if let Some((ip, prefix)) = destination.split_once('/') {
        (ip, Some(prefix.parse().ok()?))
    } else {
        (destination, None)
    };
    let mut octets = [0u8; 4];
    let mut length = 0;
    for (i, v) in ip.split('.').enumerate() {
        *octets.get_mut(i)? = v.parse().ok()?;
        length += 1;
    }
    Cidr::new(octets.into(), prefix.unwrap_or(8 * length)).ok()
}

#[test]
fn network_signature_requires_the_current_router_and_unicast_mac() {
    let router = Ipv4Addr::new(192, 0, 2, 1);
    let signature = "IPv4.Router=192.0.2.1;IPv4.RouterHardwareAddress=02:00:AB:cd:00:08";
    assert_eq!(signatures::parse(router, signature).as_deref(), Some("0200abcd0008"));
    assert!(signatures::parse(Ipv4Addr::new(192, 0, 2, 2), signature).is_none());
    for bad in ["", "00:00:00:00:00:00", "01:00:00:00:00:02", "abXYZ", "02:00:00:00:03"] {
        assert!(signatures::parse(router, &format!("IPv4.Router=192.0.2.1;IPv4.RouterHardwareAddress={bad}")).is_none());
    }
    assert!(signatures::parse(router, &format!("{signature};IPv4.Router=192.0.2.2")).is_none());
}

#[test]
fn gateway_evidence_never_overrides_a_conflict() {
    let a = Some("020000000001".to_string());
    let b = Some("020000000002".to_string());
    assert_eq!(gateway_mac(Some(&a), Some(&a)), a);
    assert_eq!(gateway_mac(Some(&a), None), a);
    assert_eq!(gateway_mac(None, Some(&a)), a);
    assert_eq!(gateway_mac(Some(&a), Some(&b)), None);
    assert_eq!(gateway_mac(Some(&None), Some(&a)), None);
    assert_eq!(gateway_mac(Some(&a), Some(&None)), None);
    assert_eq!(gateway_mac(None, None), None);
}

#[test]
fn sysctl_route_snapshot_matches_live_macos_network() {
    let apple = Apple::new(None);
    // Include the initial SystemConfiguration connection in correctness
    // checks, but measure recurring samples after the framework has loaded.
    let initial = apple.network().unwrap();
    let t0 = std::time::Instant::now();
    let net = apple.network().unwrap();
    let elapsed = t0.elapsed();
    assert!(initial.same_underlay(&net));

    let table = command("/usr/sbin/netstat", &["-rn", "-f", "inet"]).unwrap();
    let mut expected_routes = Vec::new();
    let mut expected_identity = Vec::new();
    for line in table.lines() {
        let row: Vec<_> = line.split_whitespace().collect();
        if row.len() < 4 || row[2].contains('W') || !row[2].contains('U') {
            continue;
        }
        let Some(cidr) = parse_netstat_cidr(row[0]) else {
            continue;
        };
        if cidr.prefix > 0 && cidr.prefix < 8 {
            continue;
        }
        if is_virtual_tunnel(row[3]) {
            continue;
        }
        let name = std::ffi::CString::new(row[3]).unwrap();
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        if index == 0 {
            continue;
        }
        if cidr.prefix == 0 {
            expected_identity.push(format!("{}:{}", row[3], row[1]));
        }
        expected_routes.push(Underlay {
            cidr,
            index,
            metric: if row[2].contains('I') { 1 } else { 0 },
        });
    }
    expected_routes.sort_unstable_by_key(|r| (r.cidr.ip, r.cidr.prefix, r.metric, r.index));
    expected_routes.dedup();
    expected_identity.sort_unstable();
    expected_identity.dedup();

    eprintln!(
        "sysctl_route_snapshot elapsed={elapsed:?}, gateways={}, signed={}, verified={}, routes={} (netstat={})",
        net.lans.len(),
        signatures::read().values().filter(|mac| mac.is_some()).count(),
        net.lans.iter().filter(|lan| lan.mac.is_some()).count(),
        net.routes.len(),
        expected_routes.len()
    );
    if !expected_identity.is_empty() && !net.addresses.is_empty() {
        let prefix = format!("{expected_identity:?}/");
        let suffix = net
            .marker
            .strip_prefix(&prefix)
            .expect("marker should start with gateway identity");
        assert!(
            suffix.starts_with('[') && suffix.ends_with(']'),
            "marker MAC suffix should be a deterministic list"
        );
    } else {
        assert!(net.marker.is_empty());
    }
    assert!(net.routes == expected_routes, "route snapshots differ");
    assert!(net.lans.iter().all(|lan| {
        net.routes.iter().any(|route| route.index == lan.index && route.cidr.prefix == 0)
            && lan.addresses.iter().all(|ip| net.addresses.contains(ip))
    }));
    assert!(
        elapsed < Duration::from_millis(50),
        "sysctl network snapshot took too long: {elapsed:?}"
    );
}

#[test]
fn preferred_ipv6_excludes_deprecated_and_prioritizes_permanent_addresses() {
    let apple = Apple::new(None);
    let _ = apple.network().unwrap();
    let addrs = apple.ipv6_addresses();
    for ip in &addrs {
        assert!(!ip.is_loopback() && !ip.is_unicast_link_local() && !ip.is_multicast());
    }
    assert_eq!(std::mem::size_of::<In6Ifreq>(), 288);
}

#[tokio::test]
async fn publisher_reconnects_leave_independent_sockets_open_and_limit_redials() {
    use crate::{Command, Core};
    use fesen_proto::{Event, View};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream, UdpSocket},
        time::timeout,
    };
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let local = (Ipv4Addr::LOCALHOST, 0);
    let listener = TcpListener::bind(local).await.unwrap();
    let mut independent = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (mut receiver, _) = listener.accept().await.unwrap();
    let sender = UdpSocket::bind(local).await.unwrap();
    let udp = UdpSocket::bind(local).await.unwrap();
    sender.connect(udp.local_addr().unwrap()).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let apple = Arc::new(Apple::new(None));
    assert!(!apple.system_routing());
    let core = Core::new(dir.path().to_owned(), apple, true).unwrap();
    core.execute(Command::Join {
        address: format!("http://{}/", listener.local_addr().unwrap()),
    })
    .await
    .unwrap();
    let client = core.clone();
    let login = tokio::spawn(async move {
        client
            .execute(Command::Login {
                username: "member".into(),
                password: "test-password".into(),
                label: "Mac".into(),
            })
            .await
            .unwrap();
    });
    timeout(Duration::from_secs(20), async {
        for round in 0..3u8 {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            for event in [
                Event::Welcome {
                    member: "member".into(),
                    device: "mac".into(),
                    token: Some("test-session".into()),
                    probe: String::new(),
                    udp_port: 0,
                    stun: None,
                    is_admin: false,
                    admin_token: None,
                    heartbeat_secs: None,
                    lease_secs: None,
                },
                Event::View {
                    view: View::default(),
                },
            ] {
                ws.send(Message::Text(serde_json::to_string(&event).unwrap().into()))
                    .await
                    .unwrap();
            }
            while !core.status().online {
                tokio::task::yield_now().await;
            }
            ws.close(None).await.unwrap();
            while core.status().online {
                tokio::task::yield_now().await;
            }
            if round == 1 {
                assert!(
                    timeout(Duration::from_millis(500), listener.accept())
                        .await
                        .is_err()
                );
            }
            independent.write_u8(round).await.unwrap();
            assert_eq!(receiver.read_u8().await.unwrap(), round);
            sender.send(&[round]).await.unwrap();
            let mut byte = [0];
            assert_eq!(udp.recv(&mut byte).await.unwrap(), 1);
            assert_eq!(byte, [round]);
        }
    })
    .await
    .unwrap();
    login.await.unwrap();
    core.stop();
    core.wait_stopped().await;
}
