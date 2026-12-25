mod kernel;
pub(super) mod protocol;
mod resolver;

use super::{Tun, dns, interfaces, sysctl_ipv4_routes};
use crate::routing::protects_route;
use fesen_acl::{Cidr, VIRTUAL};
use kernel::Interface;
use protocol::{Reply, Request};
use resolver::Resolver;
use std::{
    collections::HashMap,
    io::{self, Read},
    net::{IpAddr, Ipv4Addr},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::net::{UnixListener, UnixStream},
    },
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub const PROTOCOL_VERSION: u32 = 1;
pub const HELPER_LABEL: &str = "io.fesen.client.netd";
pub const HELPER_BIN_PATH: &str = "/Library/PrivilegedHelperTools/io.fesen.client.netd";
pub const LAUNCHD_PLIST_PATH: &str = "/Library/LaunchDaemons/io.fesen.client.netd.plist";
pub const SOCKET_PATH: &str = "/var/run/io.fesen.client.netd.sock";
pub const RESOLVER_DIR: &str = "/etc/resolver";
pub const RESOLVER_PATH: &str = "/etc/resolver/fesen";
pub const RESOLVER_HEADER: &str = "# managed by fesen netd";

pub(super) fn resolver_ready(configured: bool) -> bool {
    Resolver::system().available(configured)
}

fn allowed(route: Cidr) -> bool {
    if !(8..=32).contains(&route.prefix) {
        return false;
    }
    let shared = Cidr {
        ip: Ipv4Addr::new(100, 64, 0, 0),
        prefix: 10,
    }
    .range();
    let range = route.range();
    [range.start, range.end]
        .into_iter()
        .all(|ip| ip.is_private() || shared.contains(ip) || VIRTUAL.contains(ip))
}

fn validate(tun: &Tun) -> io::Result<Ipv4Addr> {
    let address = tun
        .address
        .filter(|&ip| VIRTUAL.contains(ip))
        .ok_or_else(|| io::Error::other("invalid address"))?;
    if tun
        .dns
        .is_some_and(|ip| ip == address || !VIRTUAL.contains(ip))
        || tun.routes.len() > 2048
        || !tun.routes.iter().copied().all(allowed)
    {
        return Err(io::Error::other("invalid routes or resolver"));
    }
    Ok(address)
}

fn conflicts(route: Cidr, protected: &[Cidr], hosts: &[Ipv4Addr]) -> bool {
    let range = route.range();
    hosts.iter().any(|&ip| range.contains(ip))
        || protected
            .iter()
            .any(|r| protects_route(*r) && range.intersects(&r.range()))
}

#[derive(Default)]
struct Session {
    owner: Option<RawFd>,
    interface: Option<Interface>,
}

impl Session {
    fn disconnect(&mut self, fd: RawFd) {
        if self.owner == Some(fd) {
            self.interface = None;
            self.owner = None;
        }
    }

    fn apply(&mut self, tun: Tun, reply: &mut Reply) -> io::Result<()> {
        let address = validate(&tun)?;
        let own = self.interface.as_ref().map(|i| i.index);
        let snapshot = sysctl_ipv4_routes(own, &HashMap::new())?;
        let mut protected = snapshot.protected;
        protected.extend(snapshot.routes.iter().map(|r| r.cidr));
        let mut hosts = snapshot.default_gateways;
        hosts.extend(dns::read(self.interface.as_ref().and_then(|i| i.dns))?);
        for (_, ip, index) in interfaces()? {
            if Some(index) != own
                && let IpAddr::V4(ip) = ip
            {
                hosts.push(ip);
            }
        }
        if conflicts(
            Cidr {
                ip: address,
                prefix: 32,
            },
            &protected,
            &hosts,
        ) {
            return Err(io::Error::other("utun address in use"));
        }
        hosts.push(address);
        reply.skipped_routes = tun
            .routes
            .iter()
            .copied()
            .filter(|&r| conflicts(r, &protected, &hosts))
            .collect();
        if self.interface.as_ref().is_none_or(|i| i.address != address) {
            self.interface = None;
            self.interface = Some(Interface::open(address)?);
            reply.fd_attached = true;
        }
        let interface = self.interface.as_mut().unwrap();
        reply.dns_ready = interface.update(&tun, &snapshot.own, &mut reply.skipped_routes)?;
        reply.ifindex = interface.index;
        reply.ifname = interface.name();
        Ok(())
    }

    fn handle(&mut self, socket: &UnixStream, request: Request) -> io::Result<bool> {
        let fd = socket.as_raw_fd();
        let mut reply = Reply {
            protocol_version: PROTOCOL_VERSION,
            dns_ready: resolver_ready(self.interface.as_ref().is_some_and(|i| i.dns.is_some())),
            ..Reply::default()
        };
        let mut close = false;
        match request {
            Request::Hello => {}
            Request::OpenSession if self.owner.is_none() => self.owner = Some(fd),
            Request::OpenSession => reply.error = Some("busy".into()),
            _ if self.owner != Some(fd) => reply.error = Some("no session".into()),
            Request::Close => {
                self.disconnect(fd);
                close = true;
            }
            Request::Clear => {
                self.interface = None;
                reply.dns_ready = resolver_ready(false);
            }
            Request::Apply { tun } => {
                if let Err(err) = self.apply(tun, &mut reply) {
                    // Roll back the whole batch, including any successful additions.
                    self.interface = None;
                    reply.fd_attached = false;
                    reply.error = Some(err.to_string());
                }
            }
        }
        reply.active_session = self.owner.is_some();
        let rights = self
            .interface
            .as_ref()
            .filter(|_| reply.fd_attached)
            .map(|i| i.fd.as_raw_fd());
        protocol::send(socket, &reply, rights)?;
        Ok(!close)
    }
}

struct Peer {
    socket: UnixStream,
    frame: Vec<u8>,
    since: Instant,
}

impl Peer {
    fn read(&mut self, session: &mut Session) -> io::Result<bool> {
        let size = if self.frame.len() < 4 {
            4
        } else {
            4 + protocol::length(self.frame[..4].try_into().unwrap())?
        };
        let mut chunk = [0; 8192];
        let cap = (size - self.frame.len()).min(chunk.len());
        let n = match self.socket.read(&mut chunk[..cap]) {
            Ok(0) => return Ok(false),
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        if self.frame.is_empty() {
            self.since = Instant::now();
        }
        self.frame.extend_from_slice(&chunk[..n]);
        if self.frame.len() != size || size == 4 {
            return Ok(true);
        }
        let request = serde_json::from_slice(&self.frame[4..])?;
        self.frame.clear();
        self.since = Instant::now();
        session.handle(&self.socket, request)
    }
}

pub(super) fn peer_uid(socket: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    if unsafe { libc::getpeereid(socket.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

fn serve(listener: UnixListener, uid: u32, stop: &AtomicBool) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    let mut session = Session::default();
    let mut peers: Vec<Peer> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let mut polls = vec![libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        polls.extend(peers.iter().map(|peer| libc::pollfd {
            fd: peer.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }));
        if unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as _, 500) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        for i in (0..peers.len()).rev() {
            let peer = &mut peers[i];
            let p = polls[i + 1];
            let expired = (session.owner != Some(p.fd) || !peer.frame.is_empty())
                && peer.since.elapsed() > Duration::from_secs(5);
            if expired
                || p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                || (p.revents & libc::POLLIN != 0 && !peer.read(&mut session).unwrap_or(false))
            {
                session.disconnect(p.fd);
                peers.swap_remove(i);
            }
        }
        if polls[0].revents & libc::POLLIN != 0
            && let Ok((socket, _)) = listener.accept()
            && peer_uid(&socket).ok() == Some(uid)
            && peers.len() < 32
        {
            protocol::no_sigpipe(&socket);
            socket.set_nonblocking(true)?;
            peers.push(Peer {
                socket,
                frame: Vec::new(),
                since: Instant::now(),
            });
        }
    }
    Ok(())
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn terminate(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}

fn activate() -> io::Result<UnixListener> {
    unsafe extern "C" {
        fn launch_activate_socket(
            name: *const libc::c_char,
            fds: *mut *mut i32,
            count: *mut usize,
        ) -> i32;
    }
    let mut ptr = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        let rc = launch_activate_socket(c"Listeners".as_ptr(), &mut ptr, &mut count);
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        let sockets: Vec<_> = (0..count)
            .map(|i| UnixListener::from_raw_fd(*ptr.add(i)))
            .collect();
        libc::free(ptr.cast());
        let [listener] =
            <[_; 1]>::try_from(sockets).map_err(|_| io::Error::other("expected one listener"))?;
        Ok(listener)
    }
}

pub fn main_entry() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut uid = None;
    let mut socket = None;
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| io::Error::other("missing value"))?;
        match flag.as_str() {
            "--uid" if uid.is_none() => {
                uid = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| io::Error::other("invalid uid"))?,
                )
            }
            "--socket" if socket.is_none() => socket = Some(value),
            _ => return Err(io::Error::other("invalid arguments")),
        }
    }
    let uid = uid.ok_or_else(|| io::Error::other("missing --uid"))?;
    let listener = match socket {
        Some(path) => UnixListener::bind(path)?,
        None => activate()?,
    };
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGINT, terminate as *const () as usize);
        libc::signal(libc::SIGTERM, terminate as *const () as usize);
    }
    let _ = Resolver::system().configure(None);
    serve(listener, uid, &STOP)
}

#[cfg(test)]
mod tests;
