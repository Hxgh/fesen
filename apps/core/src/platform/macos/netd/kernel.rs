use super::{Resolver, Tun};
use crate::platform::{MTU, macos::sysctl_ipv4_routes};
use fesen_acl::Cidr;
use std::{
    collections::{HashMap, HashSet},
    ffi::CStr,
    io,
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

// Darwin sys/sockio.h: _IOW/_IOWR('i', number, ifreq/ifaliasreq).
const SIOCSIFFLAGS: u64 = 0x8020_6910;
const SIOCGIFFLAGS: u64 = 0xc020_6911;
const SIOCDIFADDR: u64 = 0x8020_6919;
const SIOCAIFADDR: u64 = 0x8040_691a;
const SIOCSIFMTU: u64 = 0x8020_6934;
const _: () = assert!(size_of::<libc::ifreq>() == 32 && size_of::<libc::ifaliasreq>() == 64);

fn check(result: i32) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn socket(domain: i32, kind: i32, protocol: i32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(domain, kind, protocol) };
    check(fd)?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn addr(ip: Ipv4Addr) -> libc::sockaddr {
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sa.sin_len = size_of::<libc::sockaddr_in>() as u8;
    sa.sin_family = libc::AF_INET as u8;
    sa.sin_addr.s_addr = u32::from_ne_bytes(ip.octets());
    unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(sa) }
}

type Name = [libc::c_char; libc::IFNAMSIZ];

pub(super) struct Interface {
    pub fd: OwnedFd,
    pub index: u32,
    pub address: Ipv4Addr,
    pub dns: Option<Ipv4Addr>,
    name: Name,
    ctl: OwnedFd,
    route: OwnedFd,
    installed: HashSet<Cidr>,
}

impl Interface {
    pub fn open(address: Ipv4Addr) -> io::Result<Self> {
        let fd = socket(libc::PF_SYSTEM, libc::SOCK_DGRAM, libc::SYSPROTO_CONTROL)?;
        let raw = fd.as_raw_fd();
        let mut name: Name = [0; libc::IFNAMSIZ];
        unsafe {
            let mut info: libc::ctl_info = std::mem::zeroed();
            for (dst, &byte) in info.ctl_name.iter_mut().zip(b"com.apple.net.utun_control") {
                *dst = byte as _;
            }
            check(libc::ioctl(raw, libc::CTLIOCGINFO, &mut info))?;
            let mut sa: libc::sockaddr_ctl = std::mem::zeroed();
            sa.sc_len = size_of::<libc::sockaddr_ctl>() as u8;
            sa.sc_family = libc::AF_SYSTEM as u8;
            sa.ss_sysaddr = libc::AF_SYS_CONTROL as u16;
            sa.sc_id = info.ctl_id;
            check(libc::connect(raw, (&raw const sa).cast(), sa.sc_len.into()))?;
            let mut len = name.len() as u32;
            check(libc::getsockopt(
                raw,
                libc::SYSPROTO_CONTROL,
                libc::UTUN_OPT_IFNAME,
                name.as_mut_ptr().cast(),
                &mut len,
            ))?;
            check(libc::fcntl(raw, libc::F_SETFL, libc::O_NONBLOCK))?;
        }
        if name[0] == 0 || !name.contains(&0) {
            return Err(io::Error::other("bad utun name"));
        }
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        if index == 0 || index > u16::MAX.into() {
            return Err(io::Error::other("bad utun index"));
        }
        let interface = Self {
            fd,
            name,
            index,
            address,
            dns: None,
            ctl: socket(libc::AF_INET, libc::SOCK_DGRAM, 0)?,
            route: socket(libc::PF_ROUTE, libc::SOCK_RAW, 0)?,
            installed: HashSet::new(),
        };
        unsafe {
            let ctl = interface.ctl.as_raw_fd();
            let mut req: libc::ifreq = std::mem::zeroed();
            req.ifr_name = name;
            req.ifr_ifru.ifru_mtu = MTU as i32;
            check(libc::ioctl(ctl, SIOCSIFMTU, &req))?;
            let mut alias: libc::ifaliasreq = std::mem::zeroed();
            alias.ifra_name = name;
            alias.ifra_addr = addr(address);
            alias.ifra_broadaddr = addr(address);
            alias.ifra_mask = addr(Ipv4Addr::BROADCAST);
            check(libc::ioctl(ctl, SIOCAIFADDR, &alias))?;
        }
        interface.set_up(true)?;
        Ok(interface)
    }

    pub fn name(&self) -> String {
        unsafe { CStr::from_ptr(self.name.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }

    fn set_up(&self, up: bool) -> io::Result<()> {
        unsafe {
            let mut req: libc::ifreq = std::mem::zeroed();
            req.ifr_name = self.name;
            let ctl = self.ctl.as_raw_fd();
            check(libc::ioctl(ctl, SIOCGIFFLAGS, &mut req))?;
            if up {
                req.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as i16;
            } else {
                req.ifr_ifru.ifru_flags &= !(libc::IFF_UP as i16);
            }
            check(libc::ioctl(ctl, SIOCSIFFLAGS, &req))
        }
    }

    fn change(&self, cidr: Cidr, op: i32) -> io::Result<()> {
        if !(8..=32).contains(&cidr.prefix) {
            return Err(io::Error::other("invalid route prefix"));
        }
        #[repr(C)]
        struct Message {
            header: libc::rt_msghdr,
            dst: libc::sockaddr,
            gateway: libc::sockaddr_dl,
            mask: libc::sockaddr,
        }
        let mut msg: Message = unsafe { std::mem::zeroed() };
        msg.header.rtm_msglen = size_of::<Message>() as u16;
        msg.header.rtm_version = libc::RTM_VERSION as u8;
        msg.header.rtm_type = op as u8;
        msg.header.rtm_index = self.index as u16;
        msg.header.rtm_flags = libc::RTF_UP | libc::RTF_STATIC;
        if cidr.prefix == 32 {
            msg.header.rtm_flags |= libc::RTF_HOST;
        }
        msg.header.rtm_addrs = libc::RTA_DST | libc::RTA_GATEWAY | libc::RTA_NETMASK;
        msg.dst = addr(cidr.ip);
        msg.gateway.sdl_len = size_of::<libc::sockaddr_dl>() as u8;
        msg.gateway.sdl_family = libc::AF_LINK as u8;
        msg.gateway.sdl_index = self.index as u16;
        msg.mask = addr((u32::MAX << (32 - cidr.prefix)).into());
        let size = size_of::<Message>();
        let written = unsafe { libc::write(self.route.as_raw_fd(), (&raw const msg).cast(), size) };
        if written < 0 {
            return Err(io::Error::last_os_error());
        }
        if written as usize != size {
            return Err(io::Error::other("short route write"));
        }
        Ok(())
    }

    // Only remove confirmed, unscoped static routes whose AF_LINK gateway
    // still refers to this utun. A route replaced by another VPN is not ours.
    fn remove(&mut self, unwanted: &[Cidr]) -> io::Result<()> {
        if unwanted.is_empty() {
            return Ok(());
        }
        let live = sysctl_ipv4_routes(Some(self.index), &HashMap::new())?.own;
        let mut error = None;
        for &route in unwanted {
            if self.installed.contains(&route)
                && live.contains(&route)
                && let Err(err) = self.change(route, libc::RTM_DELETE)
                && err.raw_os_error() != Some(libc::ESRCH)
            {
                error = Some(err);
                continue;
            }
            self.installed.remove(&route);
        }
        error.map_or(Ok(()), Err)
    }

    pub fn update(
        &mut self,
        tun: &Tun,
        live: &HashSet<Cidr>,
        skipped: &mut Vec<Cidr>,
    ) -> io::Result<bool> {
        self.installed.retain(|r| live.contains(r));
        let wanted: HashSet<_> = tun
            .routes
            .iter()
            .filter(|r| !skipped.contains(r))
            .copied()
            .collect();
        let stale: Vec<_> = self.installed.difference(&wanted).copied().collect();
        self.remove(&stale)?;
        for route in wanted {
            if self.installed.contains(&route) {
                continue;
            }
            match self.change(route, libc::RTM_ADD) {
                Ok(()) => {
                    self.installed.insert(route);
                }
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => skipped.push(route),
                Err(e) => return Err(e),
            }
        }
        let dns = tun
            .dns
            .filter(|ip| self.installed.iter().any(|r| r.range().contains(*ip)));
        let ready = Resolver::system().configure(dns).unwrap_or(false);
        self.dns = dns.filter(|_| ready);
        Ok(ready && tun.dns == dns)
    }
}

impl Drop for Interface {
    fn drop(&mut self) {
        let _ = self.set_up(false);
        unsafe {
            let mut req: libc::ifreq = std::mem::zeroed();
            req.ifr_name = self.name;
            req.ifr_ifru.ifru_addr = addr(self.address);
            libc::ioctl(self.ctl.as_raw_fd(), SIOCDIFADDR, &req);
        }
        let _ = self.remove(&self.installed.iter().copied().collect::<Vec<_>>());
        let _ = Resolver::system().configure(None);
        // OwnedFd closes the helper's copy after teardown, even on partial Apply.
    }
}
