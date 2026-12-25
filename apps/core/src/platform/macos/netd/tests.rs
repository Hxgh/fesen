use super::*;
use protocol::{call, encode, length, send};
use std::{io::Write, os::unix::net::UnixDatagram};

#[test]
fn validates_entire_routes_and_virtual_endpoints() {
    let address = VIRTUAL.start;
    let mut tun = Tun {
        address: Some(address),
        dns: Some(VIRTUAL.end),
        routes: vec![],
    };
    for (ip, prefix) in [
        (Ipv4Addr::new(10, 0, 0, 0), 8),
        (Ipv4Addr::new(172, 16, 0, 0), 12),
        (Ipv4Addr::new(192, 168, 0, 0), 16),
        (Ipv4Addr::new(100, 64, 0, 0), 10),
        (address, 15),
    ] {
        tun.routes = vec![Cidr::new(ip, prefix).unwrap()];
        assert_eq!(validate(&tun).unwrap(), address);
        tun.routes = vec![Cidr::new(ip, prefix - 1).unwrap()];
        assert!(validate(&tun).is_err());
    }
    tun.routes = vec![Cidr {
        ip: address,
        prefix: 33,
    }];
    assert!(validate(&tun).is_err());
    tun.routes = vec![Cidr::new(address, 32).unwrap(); 2049];
    assert!(validate(&tun).is_err());
    let public = Ipv4Addr::new(192, 0, 2, 1);
    tun.routes = vec![Cidr::new(public, 32).unwrap()];
    assert!(validate(&tun).is_err());
    tun.routes.clear();
    for ip in [public, address] {
        tun.dns = Some(ip);
        assert!(validate(&tun).is_err());
    }
    tun.dns = None;
    tun.address = Some(public);
    assert!(validate(&tun).is_err());
    tun.address = None;
    assert!(validate(&tun).is_err());
}

#[test]
fn protects_hosts_and_routes_but_not_split_defaults() {
    let route = Cidr::new(VIRTUAL.start, 24).unwrap();
    assert!(conflicts(route, &[], &[VIRTUAL.start]));
    assert!(conflicts(
        route,
        &[Cidr::new(VIRTUAL.start, 32).unwrap()],
        &[]
    ));
    assert!(!conflicts(
        route,
        &[Cidr::new(VIRTUAL.start, 9).unwrap()],
        &[VIRTUAL.end]
    ));
}

#[test]
fn bounded_frames_and_rights_round_trip() {
    for n in [0u32, protocol::LIMIT as u32 + 1] {
        assert!(length(n.to_be_bytes()).is_err());
    }
    let request = Request::Apply {
        tun: Tun::default(),
    };
    let bytes = encode(&request).unwrap();
    assert_eq!(
        length(bytes[..4].try_into().unwrap()).unwrap(),
        bytes.len() - 4
    );
    assert_eq!(
        serde_json::from_slice::<Request>(&bytes[4..]).unwrap(),
        request
    );
    let (client, server) = UnixStream::pair().unwrap();
    let (fd, peer) = UnixDatagram::pair().unwrap();
    send(
        &server,
        &Reply {
            fd_attached: true,
            protocol_version: PROTOCOL_VERSION,
            ..Reply::default()
        },
        Some(fd.as_raw_fd()),
    )
    .unwrap();
    drop(fd);
    let (_, received) = call(&client, &request).unwrap();
    UnixDatagram::from(received.unwrap()).send(b"ok").unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    assert_eq!(peer.recv(&mut [0; 2]).unwrap(), 2);
}

struct StopOnDrop<'a>(&'a AtomicBool);
impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn refuses_a_different_peer_uid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("netd");
    let listener = UnixListener::bind(&path).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| serve(listener, unsafe { libc::geteuid() } ^ 1, &stop).unwrap());
        let _guard = StopOnDrop(&stop);
        let socket = UnixStream::connect(path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert!(call(&socket, &Request::Hello).is_err());
    });
}

#[test]
fn probes_do_not_steal_or_block_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("netd");
    let listener = UnixListener::bind(&path).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| serve(listener, unsafe { libc::geteuid() }, &stop));
        let guard = StopOnDrop(&stop);
        let connect = || {
            let socket = UnixStream::connect(&path).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            socket
        };
        let owner = connect();
        let mut stalled = connect();
        stalled.write_all(&[0]).unwrap();
        assert!(call(&owner, &Request::Clear).is_err());
        assert!(
            call(&owner, &Request::OpenSession)
                .unwrap()
                .0
                .active_session
        );
        let probe = connect();
        assert!(call(&probe, &Request::Hello).unwrap().0.active_session);
        assert!(call(&probe, &Request::OpenSession).is_err());
        assert!(call(&owner, &Request::Clear).unwrap().0.active_session);
        assert!(!call(&owner, &Request::Close).unwrap().0.active_session);
        assert!(
            call(&probe, &Request::OpenSession)
                .unwrap()
                .0
                .active_session
        );
        drop(probe);
        let other = connect();
        assert!(!call(&other, &Request::Hello).unwrap().0.active_session);
        drop(guard);
        worker.join().unwrap().unwrap();
    });
}
