use fesen_acl::Cidr;
use fesen_proto::{Code, DeviceOs};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, UdpSocket},
    time::Duration,
};
use tokio::{
    net::{TcpSocket, TcpStream},
    sync::mpsc,
    time::timeout,
};

#[cfg(target_os = "android")]
pub mod android;
mod lan;
pub(crate) use lan::LanKey;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

pub const MTU: usize = 1500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lan {
    pub index: u32,
    pub gateway: Ipv4Addr,
    pub mac: Option<String>,
    pub addresses: Vec<Ipv4Addr>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Network {
    pub marker: String,
    pub addresses: Vec<Ipv4Addr>,
    pub routes: Vec<Underlay>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_routes: Vec<Cidr>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub private_routes_only: bool,
    pub dns: Vec<Ipv4Addr>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lans: Vec<Lan>,
}

fn is_false(value: &bool) -> bool {
    !value
}

impl Network {
    pub fn bind_index(&self, target: Option<Ipv4Addr>) -> u32 {
        self.routes
            .iter()
            .filter(|r| {
                target.map_or(r.cidr.prefix == 0, |ip| {
                    (r.cidr.prefix == 0 || r.cidr.prefix >= 8) && r.cidr.range().contains(ip)
                })
            })
            .max_by_key(|r| (r.cidr.prefix, std::cmp::Reverse(r.metric)))
            .map_or(0, |r| r.index)
    }

    pub fn known(&self) -> bool {
        !self.marker.is_empty() && !self.addresses.is_empty()
    }

    pub fn unique_local_ipv4(&self) -> Option<Ipv4Addr> {
        let [ip] = self.addresses.as_slice() else { return None };
        (self.known() && fesen_acl::valid_target_ip(*ip)).then_some(*ip)
    }

    fn marker_without_mac(part: &str) -> bool {
        part == "[]" || (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    }

    pub fn same_marker(a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        if let (Some((a_gw, a_mac)), Some((b_gw, b_mac))) = (a.split_once('/'), b.split_once('/'))
            && a_gw == b_gw
            && (Self::marker_without_mac(a_mac) || Self::marker_without_mac(b_mac))
        {
            return true;
        }
        false
    }

    pub(crate) fn same_routes(&self, other: &Self) -> bool {
        let mut a: Vec<_> = self
            .routes
            .iter()
            .map(|r| (r.cidr.ip, r.cidr.prefix, r.index))
            .collect();
        let mut b: Vec<_> = other
            .routes
            .iter()
            .map(|r| (r.cidr.ip, r.cidr.prefix, r.index))
            .collect();
        a.sort_unstable();
        a.dedup();
        b.sort_unstable();
        b.dedup();
        a == b
    }

    pub(crate) fn same_physical_underlay(&self, other: &Self) -> bool {
        self.same_gateways(other)
            && self.addresses == other.addresses
            && self.same_routes(other)
    }

    pub fn same_underlay(&self, other: &Self) -> bool {
        self.same_physical_underlay(other)
            && self.dns == other.dns
            && self.protected_routes == other.protected_routes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_dns_errors_only_expose_known_reasons_and_numeric_codes() {
        for (raw, expected) in [
            ("no_network", "no_network"),
            ("network_changed", "network_changed"),
            ("timeout", "timeout"),
            ("rcode:3", "rcode=3"),
            ("resolver_error:-1", "resolver_error(-1)"),
            ("resolver_error:--1", "resolver_error"),
            ("resolver_error:1:example.com", "resolver_error"),
            ("rcode:65536", "resolver_error"),
            ("rcode:", "resolver_error"),
            ("example.com", "resolver_error"),
        ] {
            assert_eq!(DnsReason::from_android(raw).0, expected);
        }
    }

    #[test]
    fn same_underlay_tolerates_transient_empty_gateway_mac_but_detects_mac_change() {
        let base = Network {
            marker: "[\"en0:192.0.2.1\"]/[\"en0:192.0.2.1:020000000001\"]".into(),
            addresses: vec![Ipv4Addr::new(192, 0, 2, 6)],
            routes: vec![],
            dns: vec![],
            ..Network::default()
        };
        let arp_miss = Network {
            marker: "[\"en0:192.0.2.1\"]/[]".into(),
            ..base.clone()
        };
        let roamed_router = Network {
            marker: "[\"en0:192.0.2.1\"]/[\"en0:192.0.2.1:020000000002\"]".into(),
            ..base.clone()
        };
        assert!(base.same_underlay(&arp_miss));
        assert!(arp_miss.same_underlay(&base));
        assert!(!base.same_underlay(&roamed_router));
        assert!(Network::same_marker(
            "[\"en0:192.0.2.1\"]/2",
            "[\"en0:192.0.2.1\"]/[\"en0:192.0.2.1:020000000001\"]"
        ));
        assert!(!Network::same_marker(
            "[\"en0:192.0.2.1\"]/[\"en0:192.0.2.1:020000000001\"]",
            "[\"en0:192.0.2.1\"]/[\"en0:192.0.2.1:020000000002\"]"
        ));
    }

    #[test]
    fn same_physical_underlay_ignores_protected_routes_and_dns_only() {
        let base = Network {
            marker: "[\"en0:192.0.2.1\"]/[\"en0:192.0.2.1:020000000001\"]".into(),
            addresses: vec![Ipv4Addr::new(192, 0, 2, 6)],
            routes: vec![Underlay {
                cidr: "0.0.0.0/0".parse().unwrap(),
                index: 6,
                metric: 0,
            }],
            protected_routes: vec![],
            dns: vec![Ipv4Addr::new(192, 0, 2, 53)],
            ..Network::default()
        };
        let other_utun = Network {
            protected_routes: vec!["198.51.100.2/32".parse().unwrap()],
            dns: vec![Ipv4Addr::new(203, 0, 113, 53)],
            ..base.clone()
        };
        let moved_ip = Network {
            addresses: vec![Ipv4Addr::new(192, 0, 2, 7)],
            ..base.clone()
        };
        let changed_route = Network {
            routes: vec![Underlay {
                cidr: "0.0.0.0/0".parse().unwrap(),
                index: 7,
                metric: 0,
            }],
            ..base.clone()
        };
        assert!(base.same_physical_underlay(&other_utun));
        assert!(!base.same_underlay(&other_utun));
        assert!(!base.same_physical_underlay(&moved_ip));
        assert!(!base.same_physical_underlay(&changed_route));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Underlay {
    pub cidr: Cidr,
    pub index: u32,
    #[serde(default)]
    pub metric: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Tun {
    pub address: Option<Ipv4Addr>,
    pub dns: Option<Ipv4Addr>,
    pub routes: Vec<Cidr>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub machine_id: String,
    pub os: DeviceOs,
    pub name: String,
}

pub fn hash_machine_id(os: DeviceOs, raw: &str) -> String {
    let tag = match os {
        DeviceOs::Macos => "macos",
        DeviceOs::Windows => "windows",
        DeviceOs::Android => "android",
        DeviceOs::Linux => "linux",
    };
    let digest = Sha256::digest(format!("fesen-v1:{tag}:{raw}").as_bytes());
    hex::encode(&digest[..16])
}

#[cfg(unix)]
pub(crate) fn unix_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..len]) {
            let trimmed = s.trim().trim_end_matches(".local").trim();
            if !trimmed.is_empty() {
                return trimmed.chars().take(64).collect();
            }
        }
    }
    String::new()
}

pub trait Platform: Send + Sync + 'static {
    fn same_transport(&self, before: &Network, after: &Network) -> bool {
        before.same_physical_underlay(after) && before.bind_index(None) == after.bind_index(None)
    }
    fn keep_empty_tun(&self) -> bool {
        false
    }
    fn tun_teardown_grace(&self) -> Duration {
        Duration::from_secs(12)
    }
    fn access_ready(&self) -> bool {
        true
    }
    fn device_info(&self) -> DeviceInfo {
        #[cfg(unix)]
        {
            let name = unix_hostname();
            let raw = std::fs::read_to_string("/etc/machine-id")
                .or_else(|_| std::fs::read_to_string("/var/lib/dbus/machine-id"))
                .unwrap_or_else(|_| name.clone());
            let trimmed = raw.trim();
            let fallback_name = if name.is_empty() {
                "Linux".to_owned()
            } else {
                name
            };
            let id_seed = if trimmed.is_empty() {
                fallback_name.as_str()
            } else {
                trimmed
            };
            DeviceInfo {
                machine_id: hash_machine_id(DeviceOs::Linux, id_seed),
                os: DeviceOs::Linux,
                name: fallback_name,
            }
        }
        #[cfg(not(unix))]
        DeviceInfo {
            machine_id: hash_machine_id(DeviceOs::Linux, "unknown"),
            os: DeviceOs::Linux,
            name: "Device".into(),
        }
    }
    fn local_listeners(&self, ip: Ipv4Addr) -> Vec<(u16, Option<String>)> {
        let _ = ip;
        #[cfg(target_os = "linux")]
        {
            linux_proc_listeners(ip)
        }
        #[cfg(not(target_os = "linux"))]
        Vec::new()
    }
    fn tcp_client_process(&self, _local_port: u16) -> Option<String> {
        None
    }
    fn network(&self) -> io::Result<Network>;
    fn network_poll_interval(&self) -> Duration {
        Duration::from_secs(2)
    }
    fn network_summary(&self) -> String {
        String::new()
    }
    fn protect(&self, socket: &Socket, target: Option<Ipv4Addr>) -> io::Result<()>;
    fn system_routing(&self) -> bool {
        true
    }
    fn alternate_udp(&self) -> Option<(UdpSocket, Vec<Ipv4Addr>)> {
        None
    }
    fn alternate_identity(&self) -> Option<(String, Vec<Ipv4Addr>)> {
        None
    }
    fn alias_dns_ready(&self) -> bool {
        true
    }
    #[cfg(target_os = "android")]
    fn physical_dns(&self) -> Option<android::PhysicalDns> {
        None
    }
    fn ipv6_addresses(&self) -> Vec<Ipv6Addr> {
        Vec::new()
    }
    fn ipv6_udp(&self) -> Option<(UdpSocket, Vec<Ipv6Addr>)> {
        None
    }
    fn apply(&self, tun: &Tun) -> io::Result<()>;
    fn write_packet(&self, packet: &[u8]);
    fn set_input(&self, input: mpsc::Sender<Vec<u8>>);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DnsReason(pub(crate) String);

#[cfg(any(target_os = "android", test))]
impl DnsReason {
    fn from_android(raw: &str) -> Self {
        if matches!(raw, "no_network" | "network_changed" | "timeout") {
            return Self(raw.to_owned());
        }
        if let Some(code) = raw
            .strip_prefix("rcode:")
            .and_then(|n| n.parse::<u16>().ok())
        {
            return Self(format!("rcode={code}"));
        }
        if let Some(code) = raw
            .strip_prefix("resolver_error:")
            .and_then(|n| n.parse::<i32>().ok())
        {
            return Self(format!("resolver_error({code})"));
        }
        Self("resolver_error".to_owned())
    }
}

impl std::fmt::Display for DnsReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DnsReason {}

pub(crate) async fn resolve_ipv4(
    platform: &dyn Platform,
    host: &str,
    port: u16,
) -> io::Result<Vec<SocketAddrV4>> {
    if let Ok(ip) = host.parse() {
        return Ok(vec![SocketAddrV4::new(ip, port)]);
    }
    #[cfg(target_os = "android")]
    if let Some(resolver) = platform.physical_dns() {
        let name = host.to_owned();
        let ips = tokio::task::spawn_blocking(move || resolver.lookup(&name)).await??;
        return Ok(ips
            .into_iter()
            .map(|ip| SocketAddrV4::new(ip, port))
            .collect());
    }
    #[cfg(not(target_os = "android"))]
    let _ = platform;
    Ok(tokio::net::lookup_host((host, port))
        .await?
        .filter_map(|addr| match addr {
            SocketAddr::V4(v4) => Some(v4),
            SocketAddr::V6(_) => None,
        })
        .collect())
}

#[cfg(target_os = "linux")]
fn linux_proc_listeners(target_ip: Ipv4Addr) -> Vec<(u16, Option<String>)> {
    let Ok(raw) = std::fs::read_to_string("/proc/net/tcp") else {
        return Vec::new();
    };
    let target_le = u32::from_le_bytes(target_ip.octets());
    let mut ports = std::collections::BTreeSet::new();
    for line in raw.lines().skip(1) {
        let cols: Vec<_> = line.split_whitespace().collect();
        if cols.len() < 4 || cols[3] != "0A" {
            continue;
        }
        let Some((ip_hex, port_hex)) = cols[1].split_once(':') else {
            continue;
        };
        let Ok(ip_val) = u32::from_str_radix(ip_hex, 16) else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(port_hex, 16) else {
            continue;
        };
        if (ip_val == 0 || ip_val == target_le) && port > 0 && port < 49152 {
            ports.insert(port);
        }
    }
    ports.into_iter().take(24).map(|p| (p, None)).collect()
}

pub async fn tcp(platform: &dyn Platform, target: SocketAddrV4) -> Result<TcpStream, Code> {
    tcp_timeout(platform, target, Duration::from_secs(7)).await
}

pub async fn tcp_timeout(
    platform: &dyn Platform,
    target: SocketAddrV4,
    limit: Duration,
) -> Result<TcpStream, Code> {
    let raw =
        Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).map_err(|_| Code::Internal)?;
    platform
        .protect(&raw, Some(*target.ip()))
        .map_err(|_| Code::TargetUnavailable)?;
    raw.set_nonblocking(true).map_err(|_| Code::Internal)?;
    let socket = TcpSocket::from_std_stream(raw.into());
    let conn = timeout(limit, socket.connect(SocketAddr::V4(target)))
        .await
        .map_err(|_| Code::TargetTimeout)?
        .map_err(|e| match e.kind() {
            io::ErrorKind::TimedOut => Code::TargetTimeout,
            _ => Code::TargetUnavailable,
        })?;
    let _ = conn.set_nodelay(true);
    Ok(conn)
}

pub fn udp(platform: &dyn Platform, target: Option<Ipv4Addr>) -> io::Result<UdpSocket> {
    datagram(|socket| platform.protect(socket, target))
}

pub(crate) fn datagram(protect: impl FnOnce(&Socket) -> io::Result<()>) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    protect(&sock)?;
    sock.set_nonblocking(true)?;
    sock.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).into())?;
    Ok(sock.into())
}

#[cfg(any(windows, target_os = "android", target_os = "macos", test))]
pub(crate) fn datagram6(protect: impl FnOnce(&Socket) -> io::Result<()>) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_only_v6(true)?;
    protect(&sock)?;
    sock.set_nonblocking(true)?;
    sock.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())?;
    Ok(sock.into())
}
