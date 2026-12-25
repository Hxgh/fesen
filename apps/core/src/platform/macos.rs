mod dns;
mod ffi;
pub mod netd;
mod signatures;
pub mod utun;
#[cfg(test)]
mod tests;

pub use ffi::*;

use super::{DeviceInfo, Lan, Network, Platform, Tun, Underlay, datagram6, hash_machine_id, unix_hostname};
use fesen_acl::{Cidr, valid_target_ip};
use fesen_proto::DeviceOs;
use socket2::Socket;
use std::{
    collections::HashMap,
    ffi::{CStr, c_char},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket},
    os::fd::AsRawFd,
    process::Command,
    sync::{Mutex, OnceLock, RwLock},
};
use tokio::sync::mpsc;

const NET_RT_DUMP2: libc::c_int = 7;
const RTF_UP: libc::c_int = 0x1;
const RTF_LLINFO: libc::c_int = 0x400;
const RTF_WASCLONED: libc::c_int = 0x20000;
const RTF_IFSCOPE: libc::c_int = 0x1000000;
const RTA_DST: libc::c_int = 0x1;
const RTA_GATEWAY: libc::c_int = 0x2;
const RTA_NETMASK: libc::c_int = 0x4;
const SIOCGIFAFLAG_IN6: libc::c_ulong = 0xc120_6949;
const IN6_IFF_UNUSABLE: i32 = 0x01 | 0x02 | 0x04 | 0x08 | 0x10;
const IN6_IFF_TEMPORARY: i32 = 0x80;

#[repr(C)]
struct In6Ifreq {
    ifr_name: [u8; libc::IFNAMSIZ],
    ifr_addr: libc::sockaddr_in6,
    _pad: [u8; 288 - libc::IFNAMSIZ - std::mem::size_of::<libc::sockaddr_in6>()],
}

fn ipv6_flags(sock: libc::c_int, if_name: &str, ip: Ipv6Addr) -> Option<i32> {
    let name = if_name.as_bytes();
    if name.is_empty() || name.len() >= libc::IFNAMSIZ {
        return None;
    }
    let mut req = unsafe { std::mem::zeroed::<In6Ifreq>() };
    req.ifr_name[..name.len()].copy_from_slice(name);
    req.ifr_addr.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
    req.ifr_addr.sin6_family = libc::AF_INET6 as u8;
    req.ifr_addr.sin6_addr.s6_addr = ip.octets();
    let rc = unsafe { libc::ioctl(sock, SIOCGIFAFLAG_IN6, &mut req) };
    if rc != 0 {
        return None;
    }
    let ptr = (&raw const req.ifr_addr).cast::<i32>();
    Some(unsafe { ptr.read_unaligned() })
}

fn preferred_ipv6(index: u32) -> Vec<Ipv6Addr> {
    if index == 0 {
        return Vec::new();
    }
    let Ok(ifaces) = interfaces() else {
        return Vec::new();
    };
    let sock = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0) };
    let mut ranked: Vec<(u8, Ipv6Addr)> = Vec::new();
    for (name, ip, i) in ifaces {
        if i != index || is_virtual_tunnel(&name) {
            continue;
        }
        let IpAddr::V6(ip) = ip else {
            continue;
        };
        if (ip.octets()[0] & 0xe0) != 0x20 {
            continue;
        }
        if sock >= 0
            && let Some(flags) = ipv6_flags(sock, &name, ip)
        {
            if (flags & IN6_IFF_UNUSABLE) != 0 {
                continue;
            }
            let tier = if (flags & IN6_IFF_TEMPORARY) == 0 { 0 } else { 1 };
            ranked.push((tier, ip));
        } else {
            ranked.push((0, ip));
        }
    }
    if sock >= 0 {
        unsafe { libc::close(sock) };
    }
    ranked.sort_unstable();
    ranked.dedup();
    ranked.into_iter().map(|(_, ip)| ip).collect()
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RtMsghdr2 {
    rtm_msglen: u16,
    rtm_version: u8,
    rtm_type: u8,
    rtm_index: u16,
    rtm_flags: libc::c_int,
    rtm_addrs: libc::c_int,
    rtm_refcnt: i32,
    rtm_parentflags: libc::c_int,
    rtm_reserved: libc::c_int,
    rtm_use: libc::c_int,
    rtm_inits: u32,
    rtm_rmx: [u32; 14],
}

struct Apple {
    tunnel: Option<utun::Client>,
    state: RwLock<Network>,
    snapshot: Mutex<()>,
    device: OnceLock<DeviceInfo>,
}

impl Apple {
    fn new(tunnel: Option<utun::Client>) -> Self {
        Self {
            tunnel,
            state: RwLock::new(Network::default()),
            snapshot: Mutex::new(()),
            device: OnceLock::new(),
        }
    }
}

fn hardware_uuid() -> Option<String> {
    let mut uuid = [0u8; 16];
    let ts = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::gethostuuid(uuid.as_mut_ptr(), &ts) };
    if rc == 0 && uuid.iter().any(|&b| b != 0) {
        Some(hex::encode(uuid))
    } else {
        None
    }
}

fn computer_name() -> String {
    if let Ok(raw) = command("/usr/sbin/scutil", &["--get", "ComputerName"]) {
        let name = raw.trim();
        if !name.is_empty() {
            return name.chars().take(64).collect();
        }
    }
    let host = unix_hostname();
    if host.is_empty() { "Mac".into() } else { host }
}

fn command(program: &str, args: &[&str]) -> io::Result<String> {
    let output = Command::new(program).args(args).output()?;
    if !output.status.success() {
        return Err(io::Error::other("route snapshot failed"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn roundup_sa(sa_len: usize) -> usize {
    const ALIGN: usize = std::mem::size_of::<u32>();
    if sa_len == 0 {
        ALIGN
    } else {
        1 + ((sa_len - 1) | (ALIGN - 1))
    }
}

fn is_virtual_tunnel(name: &str) -> bool {
    name.starts_with("utun")
        || name.starts_with("ipsec")
        || name.starts_with("ppp")
        || name.starts_with("gif")
        || name.starts_with("stf")
}

#[derive(Default)]
struct SysctlRoutes {
    protected: Vec<Cidr>,
    own: std::collections::HashSet<Cidr>,
    default_gateways: Vec<Ipv4Addr>,
    routes: Vec<Underlay>,
    identity: Vec<String>,
    gateways: Vec<(u32, String, Ipv4Addr)>,
    arp_macs: HashMap<(u32, Ipv4Addr), Option<String>>,
}

fn gateway_mac(signature: Option<&Option<String>>, arp: Option<&Option<String>>) -> Option<String> {
    match (signature, arp) {
        (Some(a), Some(b)) if a != b => None,
        (Some(mac), _) | (_, Some(mac)) => mac.clone(),
        _ => None,
    }
}

fn sysctl_ipv4_routes(
    own_if: Option<u32>,
    if_names: &HashMap<u32, String>,
) -> io::Result<SysctlRoutes> {
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        libc::AF_INET,
        NET_RT_DUMP2,
        0,
    ];
    let mut len: usize = 0;
    let mut buf = Vec::new();
    for attempt in 0..3 {
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if len == 0 {
            return Ok(SysctlRoutes::default());
        }
        // Pad slightly so concurrent route additions don't trigger ENOMEM.
        len = len.saturating_add(len / 8 + 4096);
        buf.resize(len, 0u8);
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            buf.truncate(len);
            break;
        }
        let err = io::Error::last_os_error();
        if attempt == 2 || err.raw_os_error() != Some(libc::ENOMEM) {
            return Err(err);
        }
    }

    let mut snapshot = SysctlRoutes::default();
    let hdr_size = std::mem::size_of::<RtMsghdr2>();
    let mut routes = Vec::with_capacity(64);
    let mut identity = Vec::new();
    let mut gateways = Vec::new();
    let mut arp_macs = HashMap::new();
    let mut offset = 0usize;
    while offset + hdr_size <= buf.len() {
        let hdr = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<RtMsghdr2>()) };
        let msglen = usize::from(hdr.rtm_msglen);
        if msglen < hdr_size || offset + msglen > buf.len() {
            return Err(io::Error::other("invalid route dump"));
        }
        let msg = &buf[offset..offset + msglen];
        offset += msglen;

        let index = u32::from(hdr.rtm_index);
        if index == 0 || (own_if != Some(index) && (hdr.rtm_flags & RTF_UP) == 0) {
            continue;
        }
        let is_cloned = (hdr.rtm_flags & RTF_WASCLONED) != 0;
        let is_llinfo = (hdr.rtm_flags & RTF_LLINFO) != 0;
        if is_cloned && !is_llinfo {
            continue;
        }

        let mut cursor = hdr_size;
        let mut dst: Option<Ipv4Addr> = None;
        let mut gateway: Option<String> = None;
        let mut gateway_ip: Option<Ipv4Addr> = None;
        let mut link_mac: Option<[u8; 6]> = None;
        let mut prefix: Option<u8> = None;

        for bit in [RTA_DST, RTA_GATEWAY, RTA_NETMASK] {
            if (hdr.rtm_addrs & bit) == 0 {
                continue;
            }
            if cursor >= msg.len() {
                break;
            }
            let sa_len = usize::from(msg[cursor]);
            let step = roundup_sa(sa_len);
            let end = cursor.saturating_add(sa_len).min(msg.len());
            let sa = &msg[cursor..end];
            cursor = cursor.saturating_add(step);

            match bit {
                RTA_DST => {
                    if sa.len() >= 8 && i32::from(sa[1]) == libc::AF_INET {
                        dst = Some(Ipv4Addr::new(sa[4], sa[5], sa[6], sa[7]));
                    }
                }
                RTA_GATEWAY => {
                    if sa.len() >= 8 && i32::from(sa[1]) == libc::AF_INET {
                        let ip = Ipv4Addr::new(sa[4], sa[5], sa[6], sa[7]);
                        gateway_ip = Some(ip);
                        gateway = Some(ip.to_string());
                    } else if sa.len() >= 4 && i32::from(sa[1]) == libc::AF_LINK {
                        let sdl_idx = u16::from_ne_bytes([sa[2], sa[3]]);
                        gateway = Some(format!("link#{sdl_idx}"));
                        if sa.len() >= 8 {
                            let nlen = usize::from(sa[5]);
                            let alen = usize::from(sa[6]);
                            let mac_start = 8usize.saturating_add(nlen);
                            if alen == 6 && sa.len() >= mac_start + 6 {
                                let mut mac = [0u8; 6];
                                mac.copy_from_slice(&sa[mac_start..mac_start + 6]);
                                if mac != [0; 6] && mac[0] & 1 == 0 {
                                    link_mac = Some(mac);
                                }
                            }
                        }
                    }
                }
                RTA_NETMASK => {
                    if sa_len == 0 {
                        prefix = Some(0);
                    } else {
                        let mut mask = [0u8; 4];
                        let avail = sa.len().saturating_sub(4).min(4);
                        if avail > 0 {
                            mask[..avail].copy_from_slice(&sa[4..4 + avail]);
                        }
                        let bits = u32::from_be_bytes(mask);
                        let ones = bits.leading_ones();
                        if bits.count_ones() == ones {
                            prefix = Some(ones as u8);
                        }
                    }
                }
                _ => {}
            }
        }

        if is_llinfo {
            if let (Some(ip), Some(mac)) = (dst, link_mac) {
                let mac = Some(hex::encode(mac));
                arp_macs.entry((index, ip))
                    .and_modify(|old| { if *old != mac { *old = None; } })
                    .or_insert(mac);
            }
            continue;
        }

        let Some(dst_ip) = dst else { continue };
        let prefix = prefix.unwrap_or(32);
        let Ok(cidr) = Cidr::new(dst_ip, prefix) else {
            continue;
        };
        if cidr.prefix > 0 && cidr.prefix < 8 {
            continue;
        }
        if Some(index) == own_if {
            if hdr.rtm_flags & (libc::RTF_STATIC | RTF_IFSCOPE) == libc::RTF_STATIC
                && gateway == Some(format!("link#{index}")) {
                snapshot.own.insert(cidr);
            }
            continue;
        }
        if prefix == 0 && let Some(ip) = gateway_ip {
            snapshot.default_gateways.push(ip);
        }
        let if_name = if_names.get(&index).cloned().unwrap_or_else(|| {
            let mut name_buf = [0 as c_char; libc::IFNAMSIZ];
            let ptr = unsafe { libc::if_indextoname(index, name_buf.as_mut_ptr()) };
            if ptr.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned()
            }
        });
        if is_virtual_tunnel(&if_name) {
            if crate::routing::protects_route(cidr) {
                snapshot.protected.push(cidr);
            }
            continue;
        }
        if cidr.prefix == 0
            && !if_name.is_empty()
            && let Some(gw) = gateway
        {
            identity.push(format!("{if_name}:{gw}"));
            if let Some(ip) = gateway_ip {
                gateways.push((index, if_name, ip));
            }
        }
        routes.push(Underlay {
            cidr,
            index,
            metric: if (hdr.rtm_flags & RTF_IFSCOPE) != 0 {
                1
            } else {
                0
            },
        });
    }
    Ok(SysctlRoutes {
        routes,
        identity,
        gateways,
        arp_macs,
        ..snapshot
    })
}

fn interfaces() -> io::Result<Vec<(String, IpAddr, u32)>> {
    unsafe {
        let mut list = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut indices: HashMap<String, u32> = HashMap::new();
        let mut position = list;
        while let Some(row) = position.as_ref() {
            position = row.ifa_next;
            if row.ifa_addr.is_null() || (*row.ifa_addr).sa_family as i32 != libc::AF_LINK {
                continue;
            }
            let dl = &*row.ifa_addr.cast::<libc::sockaddr_dl>();
            let idx = u32::from(dl.sdl_index);
            if idx != 0 {
                let name = CStr::from_ptr(row.ifa_name).to_string_lossy().into_owned();
                indices.insert(name, idx);
            }
        }
        let mut position = list;
        let mut out = Vec::new();
        while let Some(row) = position.as_ref() {
            position = row.ifa_next;
            if row.ifa_addr.is_null() || row.ifa_flags & (libc::IFF_UP as u32) == 0 {
                continue;
            }
            let addr = match (*row.ifa_addr).sa_family as i32 {
                libc::AF_INET => {
                    let ip = &*row.ifa_addr.cast::<libc::sockaddr_in>();
                    IpAddr::V4(Ipv4Addr::from(u32::from_be(ip.sin_addr.s_addr)))
                }
                libc::AF_INET6 => {
                    let ip = &*row.ifa_addr.cast::<libc::sockaddr_in6>();
                    IpAddr::V6(Ipv6Addr::from(ip.sin6_addr.s6_addr))
                }
                _ => continue,
            };
            let name = CStr::from_ptr(row.ifa_name).to_string_lossy().into_owned();
            let idx = *indices
                .entry(name.clone())
                .or_insert_with(|| libc::if_nametoindex(row.ifa_name));
            out.push((name, addr, idx));
        }
        libc::freeifaddrs(list);
        Ok(out)
    }
}

fn bind_interface(socket: &Socket, index: u32, level: i32, option: i32) -> io::Result<()> {
    if index == 0 {
        return Err(io::Error::other("no underlay"));
    }
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            option,
            (&index as *const u32).cast(),
            std::mem::size_of_val(&index) as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Platform for Apple {
    fn system_routing(&self) -> bool {
        self.tunnel.is_some()
    }

    fn device_info(&self) -> DeviceInfo {
        self.device
            .get_or_init(|| {
                let name = computer_name();
                let seed = hardware_uuid().unwrap_or_else(|| name.clone());
                DeviceInfo {
                    machine_id: hash_machine_id(DeviceOs::Macos, &seed),
                    os: DeviceOs::Macos,
                    name,
                }
            })
            .clone()
    }

    fn local_listeners(&self, target_ip: Ipv4Addr) -> Vec<(u16, Option<String>)> {
        let Ok(out) = command("/usr/sbin/lsof", &["-nP", "+c", "0", "-i4TCP", "-sTCP:LISTEN"])
        else {
            return Vec::new();
        };
        let target_str = target_ip.to_string();
        let mut found = std::collections::BTreeMap::<u16, Option<String>>::new();
        for line in out.lines().skip(1) {
            let cols: Vec<_> = line.split_whitespace().collect();
            if cols.len() < 9 {
                continue;
            }
            let proc_name = cols[0].replace("\\x20", " ");
            let name_col = cols[cols.len() - 2];
            let Some((host, port_str)) = name_col.rsplit_once(':') else {
                continue;
            };
            if host != "*" && host != target_str {
                continue;
            }
            let Ok(port) = port_str.parse::<u16>() else {
                continue;
            };
            if port > 0 && port < 49152 {
                found.entry(port).or_insert_with(|| {
                    (!proc_name.is_empty()).then(|| proc_name.chars().take(24).collect())
                });
            }
        }
        found.into_iter().take(24).collect()
    }

    fn tcp_client_process(&self, src_port: u16) -> Option<String> {
        if self.tunnel.is_some() {
            return None;
        }
        let query = format!("4TCP@127.0.0.1:{src_port}");
        let out = command("/usr/sbin/lsof", &["-nP", "-F", "c", "-i", &query]).ok()?;
        let name = out
            .lines()
            .filter_map(|l| l.strip_prefix('c'))
            .map(str::trim)
            .find(|n| !n.is_empty() && *n != "fesen" && *n != "fesen-core")?;
        Some(name.chars().take(28).collect())
    }

    fn network(&self) -> io::Result<Network> {
        let _lock = self.snapshot.lock().unwrap();
        let own_if = self.tunnel.as_ref().and_then(utun::Client::ifindex);
        let ifaces = interfaces()?;
        let mut if_names = HashMap::with_capacity(ifaces.len());
        for (name, _, idx) in &ifaces {
            if *idx != 0 {
                if_names.entry(*idx).or_insert_with(|| name.clone());
            }
        }
        let SysctlRoutes {
            mut routes,
            mut identity,
            mut gateways,
            arp_macs,
            protected: mut protected_routes,
            default_gateways,
            ..
        } = sysctl_ipv4_routes(own_if, &if_names)?;
        // Some user-space VPNs add scoped routes without marking them as cloned.
        routes.sort_unstable_by_key(|r| (r.cidr.ip, r.cidr.prefix, r.metric, r.index));
        routes.dedup();
        identity.sort_unstable();
        identity.dedup();
        let mut addresses = Vec::new();
        let mut per_interface = HashMap::<u32, Vec<Ipv4Addr>>::new();
        for ip in default_gateways {
            protected_routes.push(Cidr { ip, prefix: 32 });
        }
        for (name, ip, index) in ifaces {
            if own_if == Some(index) {
                continue;
            }
            let IpAddr::V4(ip) = ip else { continue };
            if is_virtual_tunnel(&name) || fesen_acl::VIRTUAL.contains(ip) {
                protected_routes.push(Cidr { ip, prefix: 32 });
            } else if valid_target_ip(ip) {
                addresses.push(ip);
                per_interface.entry(index).or_default().push(ip);
            }
        }
        addresses.sort_unstable();
        addresses.dedup();
        gateways.sort_unstable();
        gateways.dedup();
        let signatures = signatures::read();
        let mut lans = Vec::new();
        let mut macs = Vec::new();
        for (index, name, gateway) in gateways {
            let mac = gateway_mac(
                signatures.get(&(name.clone(), gateway)),
                arp_macs.get(&(index, gateway)),
            );
            if let Some(mac) = &mac {
                macs.push(format!("{name}:{gateway}:{mac}"));
            }
            let mut addresses = per_interface.get(&index).cloned().unwrap_or_default();
            addresses.sort_unstable();
            addresses.dedup();
            lans.push(Lan { index, gateway, mac, addresses });
        }
        macs.sort_unstable();
        macs.dedup();
        let known = !identity.is_empty() && !addresses.is_empty();
        protected_routes.sort_unstable_by_key(|r| (r.ip, r.prefix));
        protected_routes.dedup();
        let net = Network {
            lans,
            marker: if known {
                format!("{identity:?}/{macs:?}")
            } else {
                String::new()
            },
            addresses,
            routes,
            protected_routes,
            private_routes_only: self.system_routing(),
            dns: dns::read(self.tunnel.as_ref().and_then(utun::Client::refresh_dns))?,
        };
        *self.state.write().unwrap() = net.clone();
        Ok(net)
    }

    fn protect(&self, socket: &Socket, target: Option<Ipv4Addr>) -> io::Result<()> {
        if self.tunnel.is_none() {
            return Ok(());
        }
        let state = self.state.read().unwrap();
        let index = if target.is_some_and(|ip| ip.is_loopback() || state.addresses.contains(&ip)) {
            unsafe { libc::if_nametoindex(c"lo0".as_ptr()) }
        } else {
            state.bind_index(target)
        };
        bind_interface(socket, index, libc::IPPROTO_IP, libc::IP_BOUND_IF)
    }

    fn ipv6_addresses(&self) -> Vec<Ipv6Addr> {
        let index = self.state.read().unwrap().bind_index(None);
        preferred_ipv6(index)
    }

    fn ipv6_udp(&self) -> Option<(UdpSocket, Vec<Ipv6Addr>)> {
        let index = self.state.read().unwrap().bind_index(None);
        let addresses = preferred_ipv6(index);
        if addresses.is_empty() {
            return None;
        }
        let socket =
            datagram6(|sock| bind_interface(sock, index, libc::IPPROTO_IPV6, libc::IPV6_BOUND_IF))
                .ok()?;
        Some((socket, addresses))
    }

    fn apply(&self, tun: &Tun) -> io::Result<()> {
        let tunnel = self
            .tunnel
            .as_ref()
            .ok_or_else(|| io::Error::other("no tunnel"))?;
        let _lock = self.snapshot.lock().unwrap();
        tunnel.apply(tun)
    }

    fn access_ready(&self) -> bool {
        self.tunnel.as_ref().is_none_or(utun::Client::access_ready)
    }

    fn alias_dns_ready(&self) -> bool {
        self.tunnel.as_ref().is_some_and(utun::Client::dns_ready)
    }

    fn write_packet(&self, packet: &[u8]) {
        if let Some(tunnel) = &self.tunnel {
            tunnel.write_packet(packet);
        }
    }

    fn set_input(&self, input: mpsc::Sender<Vec<u8>>) {
        if let Some(tunnel) = &self.tunnel {
            tunnel.set_input(input);
        }
    }
}
