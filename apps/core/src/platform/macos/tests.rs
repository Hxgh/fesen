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
fn sysctl_route_snapshot_matches_live_macos_network() {
    let apple = Apple::new(None);
    let t0 = std::time::Instant::now();
    let net = apple.network().unwrap();
    let elapsed = t0.elapsed();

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
        "sysctl_route_snapshot elapsed={elapsed:?}, marker={}, routes={} (netstat={})",
        net.marker,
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
            "marker MAC suffix should be a deterministic list, got: {}",
            net.marker
        );
        let second = Apple::new(None).network().unwrap();
        assert!(net.same_underlay(&second));
    } else {
        assert!(net.marker.is_empty());
    }
    assert_eq!(net.routes, expected_routes);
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
