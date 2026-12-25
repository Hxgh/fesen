use super::{PROTOCOL_VERSION, Tun};
use fesen_acl::Cidr;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

pub(crate) const LIMIT: usize = 256 * 1024;

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) enum Request {
    Hello,
    OpenSession,
    Apply { tun: Tun },
    Clear,
    Close,
}

#[derive(Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct Reply {
    pub protocol_version: u32,
    pub active_session: bool,
    pub dns_ready: bool,
    pub ifindex: u32,
    pub ifname: String,
    pub skipped_routes: Vec<Cidr>,
    pub fd_attached: bool,
    pub error: Option<String>,
}

pub(crate) fn length(bytes: [u8; 4]) -> io::Result<usize> {
    let n = u32::from_be_bytes(bytes) as usize;
    if !(1..=LIMIT).contains(&n) {
        return Err(io::Error::other("invalid frame length"));
    }
    Ok(n)
}

pub(crate) fn encode(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut frame = vec![0; 4];
    serde_json::to_writer(&mut frame, value)?;
    let n = (frame.len() - 4) as u32;
    length(n.to_be_bytes())?;
    frame[..4].copy_from_slice(&n.to_be_bytes());
    Ok(frame)
}

const FD_SIZE: u32 = size_of::<RawFd>() as u32;
const SPACE: usize = unsafe { libc::CMSG_SPACE(FD_SIZE) as usize };

#[repr(align(8))]
struct Control([u8; SPACE]);

pub(crate) fn no_sigpipe(socket: &UnixStream) {
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const one).cast(),
            size_of_val(&one) as libc::socklen_t,
        );
    }
}

fn wait_writable(fd: RawFd, deadline: Instant) -> io::Result<()> {
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::ErrorKind::TimedOut.into());
        };
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128).max(1) as libc::c_int;
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut p, 1, timeout_ms) };
        if rc > 0 {
            if p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            return Ok(());
        }
        if rc == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn write_all_bounded(mut socket: &UnixStream, mut buf: &[u8], deadline: Instant) -> io::Result<()> {
    while !buf.is_empty() {
        match socket.write(buf) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                wait_writable(socket.as_raw_fd(), deadline)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) fn send(socket: &UnixStream, reply: &Reply, fd: Option<RawFd>) -> io::Result<()> {
    let mut frame = encode(reply)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let Some(fd) = fd else {
        return write_all_bounded(socket, &frame, deadline);
    };
    let n = loop {
        let mut iov = libc::iovec {
            iov_base: frame.as_mut_ptr().cast(),
            iov_len: frame.len(),
        };
        let mut control = Control([0; SPACE]);
        let n = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.0.as_mut_ptr().cast();
            msg.msg_controllen = SPACE as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(FD_SIZE);
            libc::CMSG_DATA(c).cast::<RawFd>().write_unaligned(fd);
            libc::sendmsg(socket.as_raw_fd(), &msg, libc::MSG_NOSIGNAL)
        };
        if n > 0 {
            break n as usize;
        }
        let err = if n == 0 {
            io::ErrorKind::WriteZero.into()
        } else {
            io::Error::last_os_error()
        };
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == io::ErrorKind::WouldBlock {
            wait_writable(socket.as_raw_fd(), deadline)?;
            continue;
        }
        return Err(err);
    };
    write_all_bounded(socket, &frame[n..], deadline)
}

pub(crate) fn call(
    mut socket: &UnixStream,
    request: &Request,
) -> io::Result<(Reply, Option<OwnedFd>)> {
    socket.write_all(&encode(request)?)?;
    let mut header = [0u8; 4];
    let mut fd = None;
    let n = loop {
        let mut iov = libc::iovec {
            iov_base: header.as_mut_ptr().cast(),
            iov_len: header.len(),
        };
        let mut control = Control([0; SPACE]);
        let res = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.0.as_mut_ptr().cast();
            msg.msg_controllen = SPACE as _;
            let n = libc::recvmsg(socket.as_raw_fd(), &mut msg, 0);
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let c = libc::CMSG_FIRSTHDR(&msg);
            if !c.is_null()
                && (*c).cmsg_level == libc::SOL_SOCKET
                && (*c).cmsg_type == libc::SCM_RIGHTS
                && (*c).cmsg_len == libc::CMSG_LEN(FD_SIZE)
            {
                let raw = libc::CMSG_DATA(c).cast::<RawFd>().read_unaligned();
                fd = Some(OwnedFd::from_raw_fd(raw));
                if libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if msg.msg_flags & libc::MSG_CTRUNC != 0 {
                return Err(io::Error::other("truncated rights"));
            }
            n as usize
        };
        break res;
    };
    socket.read_exact(&mut header[n..])?;
    let mut bytes = vec![0; length(header)?];
    socket.read_exact(&mut bytes)?;
    let reply: Reply = serde_json::from_slice(&bytes)?;
    if let Some(error) = &reply.error {
        return Err(io::Error::other(error.clone()));
    }
    if reply.fd_attached != fd.is_some()
        || (*request != Request::Hello && reply.protocol_version != PROTOCOL_VERSION)
    {
        return Err(io::Error::other("invalid helper response"));
    }
    Ok((reply, fd))
}
