use super::{
    Tun,
    netd::{
        self, PROTOCOL_VERSION, SOCKET_PATH,
        protocol::{Reply, Request, call},
    },
};
use crate::platform::MTU;
use std::{
    io::{self, Write},
    net::Ipv4Addr,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::mpsc;

pub enum ProbeResult {
    NotInstalled,
    Ready {
        protocol_version: u32,
        active_session: bool,
        dns_ready: bool,
    },
    Outdated {
        protocol_version: u32,
    },
    Failed(String),
}

fn connect() -> io::Result<UnixStream> {
    let socket = UnixStream::connect(SOCKET_PATH)?;
    if netd::peer_uid(&socket)? != 0 {
        return Err(io::Error::other("unexpected helper uid"));
    }
    netd::protocol::no_sigpipe(&socket);
    let timeout = Some(Duration::from_secs(3));
    socket.set_read_timeout(timeout)?;
    socket.set_write_timeout(timeout)?;
    Ok(socket)
}

pub fn probe() -> ProbeResult {
    match connect().and_then(|s| call(&s, &Request::Hello)) {
        Ok((reply, _)) => {
            let protocol_version = reply.protocol_version;
            if protocol_version != PROTOCOL_VERSION {
                ProbeResult::Outdated { protocol_version }
            } else {
                ProbeResult::Ready {
                    protocol_version,
                    active_session: reply.active_session,
                    dns_ready: reply.dns_ready,
                }
            }
        }
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && !Path::new(netd::HELPER_BIN_PATH).exists()
                && !Path::new(netd::LAUNCHD_PLIST_PATH).exists() =>
        {
            ProbeResult::NotInstalled
        }
        Err(e) => ProbeResult::Failed(e.to_string()),
    }
}

const FAMILY: [u8; 4] = libc::AF_INET.to_be_bytes();

struct Reader {
    fd: Arc<OwnedFd>,
    wake: io::PipeWriter,
    worker: JoinHandle<()>,
}

impl Reader {
    fn start(fd: OwnedFd, input: mpsc::Sender<Vec<u8>>) -> io::Result<Self> {
        let fd = Arc::new(fd);
        let source = fd.clone();
        let (stop, wake) = io::pipe()?;
        let worker = thread::Builder::new()
            .name("fesen-utun".into())
            .spawn(move || {
                let mut polls = [source.as_raw_fd(), stop.as_raw_fd()].map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                let mut bytes = [0u8; MTU + 4];
                loop {
                    if unsafe { libc::poll(polls.as_mut_ptr(), 2, -1) } < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if polls[1].revents != 0
                        || polls[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
                    {
                        break;
                    }
                    if polls[0].revents & libc::POLLIN == 0 {
                        continue;
                    }
                    let n = unsafe {
                        libc::read(source.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len())
                    };
                    if n < 0
                        && matches!(
                            io::Error::last_os_error().kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        )
                    {
                        continue;
                    }
                    if n <= 0 {
                        break;
                    }
                    if n >= 24
                        && bytes[..4] == FAMILY
                        && bytes[4] >> 4 == 4
                        && matches!(
                            input.try_send(bytes[4..n as usize].to_vec()),
                            Err(mpsc::error::TrySendError::Closed(_))
                        )
                    {
                        break;
                    }
                }
            })?;
        Ok(Self { fd, wake, worker })
    }

    fn stop(mut self) {
        let _ = self.wake.write_all(&[1]);
        let _ = self.worker.join();
    }

    fn write(&self, packet: &[u8]) {
        if !(20..=MTU).contains(&packet.len()) || packet[0] >> 4 != 4 {
            return;
        }
        let iov = [&FAMILY[..], packet].map(|part| libc::iovec {
            iov_base: part.as_ptr().cast_mut().cast(),
            iov_len: part.len(),
        });
        unsafe {
            libc::writev(self.fd.as_raw_fd(), iov.as_ptr(), 2);
        }
    }
}

fn open() -> io::Result<(UnixStream, Reply)> {
    let socket = connect()?;
    let (reply, _) = call(&socket, &Request::OpenSession)?;
    Ok((socket, reply))
}

fn live(socket: &UnixStream) -> bool {
    loop {
        let mut p = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // No unsolicited messages: readable between requests means EOF.
        let rc = unsafe { libc::poll(&mut p, 1, 0) };
        if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return rc == 0;
    }
}

pub(super) struct Client {
    control: Mutex<Option<UnixStream>>,
    reader: Mutex<Option<Reader>>,
    input: OnceLock<mpsc::Sender<Vec<u8>>>,
    own_ifindex: AtomicU32,
    dns_ready: AtomicBool,
    dns: Mutex<Option<Ipv4Addr>>,
}

impl Client {
    pub fn try_open() -> io::Result<Self> {
        let (socket, reply) = open()?;
        Ok(Self {
            control: Mutex::new(Some(socket)),
            reader: Mutex::new(None),
            input: OnceLock::new(),
            own_ifindex: AtomicU32::new(0),
            dns_ready: AtomicBool::new(reply.dns_ready),
            dns: Mutex::new(None),
        })
    }

    pub fn ifindex(&self) -> Option<u32> {
        let index = self.own_ifindex.load(Ordering::Acquire);
        (index != 0).then_some(index)
    }

    // Called from the existing network snapshot, never from the packet path.
    // Notice a replacement or removal even when the tunnel itself is unchanged.
    pub fn refresh_dns(&self) -> Option<Ipv4Addr> {
        let dns = *self.dns.lock().unwrap();
        self.dns_ready
            .store(netd::resolver_ready(dns.is_some()), Ordering::Release);
        dns
    }

    pub fn dns_ready(&self) -> bool {
        self.dns_ready.load(Ordering::Acquire)
    }

    pub fn set_input(&self, input: mpsc::Sender<Vec<u8>>) {
        let _ = self.input.set(input);
    }

    pub fn access_ready(&self) -> bool {
        if self.ifindex().is_none() {
            return true;
        }
        let control = self.control.lock().unwrap();
        control.as_ref().is_some_and(live)
            && self
                .reader
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|r| !r.worker.is_finished())
    }

    pub fn write_packet(&self, packet: &[u8]) {
        if let Some(reader) = self.reader.lock().unwrap().as_ref() {
            reader.write(packet);
        }
    }

    fn stop_reader(&self) {
        self.own_ifindex.store(0, Ordering::Release);
        *self.dns.lock().unwrap() = None;
        if let Some(reader) = self.reader.lock().unwrap().take() {
            reader.stop();
        }
    }

    pub fn apply(&self, tun: &Tun) -> io::Result<()> {
        let mut control = self.control.lock().unwrap();
        if !control.as_ref().is_some_and(live) {
            *control = None;
            self.stop_reader();
            if tun.address.is_none() {
                return Ok(());
            }
            *control = Some(open()?.0);
        }
        let socket = control.as_ref().unwrap();
        let result = self.update(socket, tun);
        if result.is_err() {
            *control = None;
            self.stop_reader();
        }
        result
    }

    fn update(&self, socket: &UnixStream, tun: &Tun) -> io::Result<()> {
        if tun.address.is_none() {
            self.stop_reader();
            let (reply, _) = call(socket, &Request::Clear)?;
            self.dns_ready.store(reply.dns_ready, Ordering::Release);
            return Ok(());
        }
        if self
            .reader
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| r.worker.is_finished())
        {
            self.stop_reader();
            call(socket, &Request::Clear)?;
        }
        let (reply, fd) = call(socket, &Request::Apply { tun: tun.clone() })?;
        if !reply.skipped_routes.is_empty() || reply.ifindex == 0 {
            return Err(io::Error::other("route conflict; refresh network"));
        }
        if let Some(fd) = fd {
            self.stop_reader();
            let input = self
                .input
                .get()
                .ok_or_else(|| io::Error::other("missing packet input"))?;
            let reader = Reader::start(fd, input.clone())?;
            *self.reader.lock().unwrap() = Some(reader);
            self.own_ifindex.store(reply.ifindex, Ordering::Release);
        } else if self.ifindex() != Some(reply.ifindex) {
            return Err(io::Error::other("missing utun descriptor"));
        }
        *self.dns.lock().unwrap() = tun.dns.filter(|_| reply.dns_ready);
        self.dns_ready.store(reply.dns_ready, Ordering::Release);
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop_reader();
        if let Some(socket) = self.control.get_mut().unwrap().take() {
            let _ = call(&socket, &Request::Close);
        }
    }
}

#[test]
fn reader_strips_and_writer_restores_ipv4_header_and_wakes_on_stop() {
    use std::os::unix::net::UnixDatagram;
    let (tun, peer) = UnixDatagram::pair().unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let reader = Reader::start(tun.into(), tx).unwrap();
    let packet = [0x45; 20];
    reader.write(&packet);
    let mut wire = [0; 24];
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    assert_eq!(peer.recv(&mut wire).unwrap(), wire.len());
    assert_eq!(wire[..4], FAMILY);
    peer.send(&wire).unwrap();
    let start = std::time::Instant::now();
    while rx.is_empty() && start.elapsed() < Duration::from_secs(1) {
        thread::yield_now();
    }
    assert_eq!(rx.try_recv().unwrap(), packet);
    reader.stop();
}
