use super::{DeviceInfo, Network, Platform, Tun, datagram, datagram6, hash_machine_id};
use crate::{Core, eco_bridge::EcoBridge, ipc, local::Local, packets::ResolverHealth};
use fesen_proto::DeviceOs;
use jni::{
    JNIEnv, JavaVM,
    objects::{GlobalRef, JByteArray, JObject, JString, JValue},
};
use serde::Deserialize;
use socket2::Socket;
use std::{
    fs::File,
    io::{self, Read},
    net::{Ipv4Addr, Ipv6Addr, UdpSocket},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

struct Device {
    wire: File,
    wake_write: OwnedFd,
    done: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Device {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        let signal: u8 = 1;
        unsafe {
            libc::write(
                self.wake_write.as_raw_fd(),
                (&signal as *const u8).cast(),
                1,
            );
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }
    Ok((read_fd, write_fd))
}

struct Phone {
    vm: Arc<JavaVM>,
    service: GlobalRef,
    input: OnceLock<mpsc::Sender<Vec<u8>>>,
    device: RwLock<Option<Device>>,
    underlay: RwLock<Underlay>,
    info: OnceLock<DeviceInfo>,
    core: OnceLock<Weak<Core>>,
    runtime: OnceLock<tokio::runtime::Handle>,
    delegated: AtomicBool,
    eco_ready: AtomicBool,
    eco_bridge: Mutex<Option<Arc<EcoBridge>>>,
}

// Owned JNI handles let blocking system resolver calls run off the core's workers.
pub struct PhysicalDns {
    vm: Arc<JavaVM>,
    service: GlobalRef,
    pub(crate) health: Arc<Mutex<ResolverHealth>>,
}

impl PhysicalDns {
    pub(super) fn lookup(&self, host: &str) -> io::Result<Vec<Ipv4Addr>> {
        let mut env = self.vm.attach_current_thread().map_err(Phone::error)?;
        let host = env.new_string(host).map_err(Phone::error)?;
        let ips = env
            .call_method(
                self.service.as_obj(),
                "resolveIpv4",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&host)],
            )
            .and_then(|r| r.l())
            .map_err(Phone::error)?;
        let ips: String = env
            .get_string(&JString::from(ips))
            .map_err(Phone::error)?
            .into();
        if let Some(reason) = ips.strip_prefix("err:") {
            return Err(io::Error::other(super::DnsReason::from_android(reason)));
        }
        Ok(ips.split(',').filter_map(|ip| ip.parse().ok()).collect())
    }

    pub(crate) fn query(&self, query: &[u8]) -> io::Result<Vec<u8>> {
        let mut env = self.vm.attach_current_thread().map_err(Phone::error)?;
        let query = env.byte_array_from_slice(query).map_err(Phone::error)?;
        let result = env
            .call_method(
                self.service.as_obj(),
                "resolveDns",
                "([B)[B",
                &[JValue::Object(&query)],
            )
            .and_then(|r| r.l())
            .map_err(Phone::error)?;
        env.convert_byte_array(JByteArray::from(result))
            .map_err(Phone::error)
    }
}

#[derive(Deserialize, Default)]
struct Underlay {
    handle: String,
    #[serde(default)]
    resolver: String,
    #[serde(skip)]
    health: Arc<Mutex<ResolverHealth>>,
    alternate: Option<Alternate>,
    #[serde(default)]
    ipv6: Vec<Ipv6Addr>,
}

#[derive(Clone, Deserialize)]
struct Alternate {
    handle: String,
    addresses: Vec<Ipv4Addr>,
}

impl Phone {
    fn error(e: impl std::fmt::Display) -> io::Error {
        io::Error::other(e.to_string())
    }

    // Diagnostics must not leave a pending Java exception on a core worker.
    fn diagnostic(&self, method: &str) -> String {
        let Ok(mut env) = self.vm.attach_current_thread() else {
            return String::new();
        };
        env.call_method(self.service.as_obj(), method, "()Ljava/lang/String;", &[])
            .and_then(|v| v.l())
            .and_then(|s| env.get_string(&JString::from(s)).map(String::from))
            .unwrap_or_else(|_| {
                let _ = env.exception_clear();
                String::new()
            })
    }

    fn bind(&self, socket: &Socket, target: Option<Ipv4Addr>, alternate: &str) -> io::Result<()> {
        let mut env = self.vm.attach_current_thread().map_err(Self::error)?;
        let handle = env
            .new_string(&self.underlay.read().unwrap().handle)
            .map_err(Self::error)?;
        let target = env
            .new_string(target.map_or_else(String::new, |ip| ip.to_string()))
            .map_err(Self::error)?;
        let alternate = env.new_string(alternate).map_err(Self::error)?;
        let allowed = env
            .call_method(
                self.service.as_obj(),
                "protectSocket",
                "(ILjava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z",
                &[
                    JValue::Int(socket.as_raw_fd()),
                    JValue::Object(&handle),
                    JValue::Object(&target),
                    JValue::Object(&alternate),
                ],
            )
            .and_then(|r| r.z())
            .map_err(Self::error)?;
        if allowed {
            Ok(())
        } else {
            Err(io::Error::other("cannot protect socket"))
        }
    }

    fn clear_eco_lease(&self) {
        self.eco_ready.store(false, Ordering::Release);
        if let Some(bridge) = self.eco_bridge.lock().unwrap().take() {
            bridge.stop();
        }
        if let Ok(mut env) = self.vm.attach_current_thread() {
            let _ = env.call_method(self.service.as_obj(), "clearEcoLease", "()V", &[]);
            let _ = env.exception_clear();
        }
    }

    fn apply_delegated(&self, tun: &Tun) -> io::Result<()> {
        // Drop any standalone TUN before exposing the Eco-VPN bridge.
        self.device.write().unwrap().take();
        if tun.address.is_none() {
            self.clear_eco_lease();
            return Ok(());
        }
        let bridge = {
            let mut slot = self.eco_bridge.lock().unwrap();
            if let Some(existing) = slot.as_ref() {
                existing.clone()
            } else {
                let core = self
                    .core
                    .get()
                    .and_then(|w| w.upgrade())
                    .ok_or_else(|| io::Error::other("core unavailable"))?;
                let handle = self
                    .runtime
                    .get()
                    .ok_or_else(|| io::Error::other("runtime unavailable"))?;
                let started = handle.block_on(EcoBridge::start(core))?;
                let arc = Arc::new(started);
                *slot = Some(arc.clone());
                arc
            }
        };
        let mut cidrs: Vec<String> = Vec::with_capacity(tun.routes.len() + 1);
        cidrs.push("198.18.0.0/16".to_owned());
        for route in &tun.routes {
            let s = route.to_string();
            if !cidrs.contains(&s) {
                cidrs.push(s);
            }
        }
        let lease = serde_json::json!({
            "id": "fesen",
            "socks5_port": bridge.socks5_port,
            "username": bridge.username,
            "password": bridge.password,
            "dns_port": bridge.dns_port,
            "domains": ["fesen"],
            "cidrs": cidrs,
            "allow_in_residential": false,
        });
        let mut env = self.vm.attach_current_thread().map_err(Self::error)?;
        let payload = env.new_string(lease.to_string()).map_err(Self::error)?;
        let ok = env
            .call_method(
                self.service.as_obj(),
                "syncEcoLease",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&payload)],
            )
            .and_then(|r| r.z())
            .map_err(Self::error)?;
        if ok {
            self.eco_ready.store(true, Ordering::Release);
            Ok(())
        } else {
            self.eco_ready.store(false, Ordering::Release);
            Err(io::Error::other("Eco-VPN lease sync failed"))
        }
    }
}

impl Platform for Phone {
    fn keep_empty_tun(&self) -> bool {
        true
    }
    fn access_ready(&self) -> bool {
        if self.delegated.load(Ordering::Acquire) {
            self.eco_bridge.lock().unwrap().is_some() && self.eco_ready.load(Ordering::Acquire)
        } else {
            self.device
                .read()
                .unwrap()
                .as_ref()
                .and_then(|device| device.reader.as_ref())
                .is_some_and(|reader| !reader.is_finished())
        }
    }
    fn same_transport(&self, before: &Network, after: &Network) -> bool {
        let default_route = |r: &&super::Underlay| r.cidr.prefix == 0;
        before.marker == after.marker
            && before.addresses == after.addresses
            && before
                .routes
                .iter()
                .filter(default_route)
                .eq(after.routes.iter().filter(default_route))
    }
    fn network_poll_interval(&self) -> Duration {
        // Android pushes physical network changes via ConnectivityManager.NetworkCallback;
        // keep only a low-frequency safety net so the phone CPU and radio can sleep cleanly.
        Duration::from_secs(300)
    }
    fn network_summary(&self) -> String {
        self.diagnostic("networkSummary")
    }
    fn physical_dns(&self) -> Option<PhysicalDns> {
        Some(PhysicalDns {
            vm: self.vm.clone(),
            service: self.service.clone(),
            health: self.underlay.read().unwrap().health.clone(),
        })
    }
    fn alias_dns_ready(&self) -> bool {
        let underlay = self.underlay.read().unwrap();
        !underlay.resolver.is_empty()
            && underlay
                .health
                .lock()
                .unwrap()
                .ready(std::time::Instant::now())
    }
    fn device_info(&self) -> DeviceInfo {
        self.info
            .get_or_init(|| {
                #[derive(Deserialize)]
                struct RawDevice {
                    machine_id: String,
                    name: String,
                }
                let parsed = (|| -> io::Result<RawDevice> {
                    let mut env = self.vm.attach_current_thread().map_err(Self::error)?;
                    let value = env
                        .call_method(
                            self.service.as_obj(),
                            "deviceJson",
                            "()Ljava/lang/String;",
                            &[],
                        )
                        .and_then(|r| r.l())
                        .map_err(Self::error)?;
                    let string = JString::from(value);
                    let text: String = env.get_string(&string).map_err(Self::error)?.into();
                    serde_json::from_str(&text).map_err(Self::error)
                })();
                match parsed {
                    Ok(raw) => {
                        let name = if raw.name.trim().is_empty() {
                            "Android".to_owned()
                        } else {
                            raw.name.trim().chars().take(64).collect()
                        };
                        let seed = if raw.machine_id.trim().is_empty() {
                            name.as_str()
                        } else {
                            raw.machine_id.trim()
                        };
                        DeviceInfo {
                            machine_id: hash_machine_id(DeviceOs::Android, seed),
                            os: DeviceOs::Android,
                            name,
                        }
                    }
                    Err(_) => DeviceInfo {
                        machine_id: hash_machine_id(DeviceOs::Android, "android"),
                        os: DeviceOs::Android,
                        name: "Android".into(),
                    },
                }
            })
            .clone()
    }
    fn network(&self) -> io::Result<Network> {
        let mut env = self.vm.attach_current_thread().map_err(Self::error)?;
        let value = env
            .call_method(
                self.service.as_obj(),
                "networkJson",
                "()Ljava/lang/String;",
                &[],
            )
            .and_then(|r| r.l())
            .map_err(Self::error)?;
        let string = JString::from(value);
        let text: String = env.get_string(&string).map_err(Self::error)?.into();
        #[derive(Deserialize)]
        struct Snapshot {
            #[serde(flatten)]
            network: Network,
            #[serde(flatten)]
            underlay: Underlay,
        }
        let mut snapshot: Snapshot = serde_json::from_str(&text).map_err(Self::error)?;
        let mut current = self.underlay.write().unwrap();
        // Late answers on the previous physical network must not affect its replacement.
        if current.handle == snapshot.underlay.handle
            && current.resolver == snapshot.underlay.resolver
        {
            snapshot.underlay.health = current.health.clone();
        }
        *current = snapshot.underlay;
        Ok(snapshot.network)
    }

    fn protect(&self, socket: &Socket, target: Option<Ipv4Addr>) -> io::Result<()> {
        self.bind(socket, target, "")
    }

    fn alternate_udp(&self) -> Option<(UdpSocket, Vec<Ipv4Addr>)> {
        let alternate = self.underlay.read().unwrap().alternate.clone()?;
        let socket = datagram(|socket| self.bind(socket, None, &alternate.handle)).ok()?;
        Some((socket, alternate.addresses))
    }

    fn alternate_identity(&self) -> Option<(String, Vec<Ipv4Addr>)> {
        self.underlay
            .read()
            .unwrap()
            .alternate
            .as_ref()
            .map(|a| (a.handle.clone(), a.addresses.clone()))
    }

    fn ipv6_addresses(&self) -> Vec<Ipv6Addr> {
        let mut addresses: Vec<Ipv6Addr> = self
            .underlay
            .read()
            .unwrap()
            .ipv6
            .iter()
            .copied()
            .filter(|ip| ip.octets()[0] & 0xe0 == 0x20)
            .collect();
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    fn ipv6_udp(&self) -> Option<(UdpSocket, Vec<Ipv6Addr>)> {
        let addresses = self.ipv6_addresses();
        if addresses.is_empty() {
            return None;
        }
        let socket = datagram6(|socket| self.bind(socket, None, "")).ok()?;
        Some((socket, addresses))
    }

    fn apply(&self, tun: &Tun) -> io::Result<()> {
        if self.delegated.load(Ordering::Acquire) {
            return self.apply_delegated(tun);
        }
        if self.eco_bridge.lock().unwrap().is_some() || self.eco_ready.load(Ordering::Acquire) {
            self.clear_eco_lease();
        }
        let mut env = self.vm.attach_current_thread().map_err(Self::error)?;
        let setup = env
            .new_string(serde_json::to_string(tun).map_err(Self::error)?)
            .map_err(Self::error)?;
        let fd = env
            .call_method(
                self.service.as_obj(),
                "configureTun",
                "(Ljava/lang/String;)I",
                &[JValue::Object(&setup)],
            )
            .and_then(|r| r.i())
            .map_err(Self::error)?;
        if tun.address.is_none() {
            self.device.write().unwrap().take();
            return Ok(());
        }
        if fd < 0 {
            return Err(io::Error::other("VpnService failed to establish"));
        }
        let wire = unsafe { File::from_raw_fd(fd) };
        let mut reader = wire.try_clone()?;
        let input = self
            .input
            .get()
            .cloned()
            .ok_or_else(|| io::Error::other("packet input closed"))?;
        let (wake_read, wake_write) = wake_pipe()?;
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let handle = std::thread::Builder::new()
            .name("fesen-tun".into())
            .spawn(move || {
                let mut packet = [0; super::MTU];
                let mut fds = [
                    libc::pollfd {
                        fd: reader.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_read.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                while !stop.load(Ordering::Acquire) {
                    fds[0].revents = 0;
                    fds[1].revents = 0;
                    let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                    if ready < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if stop.load(Ordering::Acquire) || fds[1].revents != 0 {
                        break;
                    }
                    if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                        break;
                    }
                    if fds[0].revents & libc::POLLIN == 0 {
                        continue;
                    }
                    // Drain all queued non-blocking TUN packets before polling again.
                    loop {
                        match reader.read(&mut packet) {
                            Ok(0) => return,
                            Ok(n) => {
                                let _ = input.try_send(packet[..n].to_vec());
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => return,
                        }
                    }
                }
            })?;
        *self.device.write().unwrap() = Some(Device {
            wire,
            wake_write,
            done,
            reader: Some(handle),
        });
        Ok(())
    }

    fn write_packet(&self, packet: &[u8]) {
        if let Some(device) = self.device.read().unwrap().as_ref() {
            unsafe {
                libc::write(
                    device.wire.as_raw_fd(),
                    packet.as_ptr().cast(),
                    packet.len(),
                );
            }
        }
    }

    fn set_input(&self, input: mpsc::Sender<Vec<u8>>) {
        let _ = self.input.set(input);
    }
}

pub struct Engine {
    core: Arc<Core>,
    phone: Arc<Phone>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Engine {
    pub fn can_resume(path: &Path) -> bool {
        Local::load(path).is_ok_and(|local| local.session.is_some())
    }

    pub fn running(&self) -> bool {
        self.core.running()
    }

    pub fn set_delegated(&self, delegated: bool) {
        let prev = self.phone.delegated.swap(delegated, Ordering::AcqRel);
        self.phone.eco_ready.store(false, Ordering::Release);
        if delegated {
            // Immediately release the standalone TUN fd so Android sees it closed cleanly.
            self.phone.device.write().unwrap().take();
        } else if prev {
            self.phone.clear_eco_lease();
        }
        self.core.notify_access_changed();
    }

    pub fn refresh_eco_lease(&self) {
        if self.phone.delegated.load(Ordering::Acquire) {
            self.phone.eco_ready.store(false, Ordering::Release);
            self.core.notify_access_changed();
        }
    }

    pub fn start(
        mut env: JNIEnv<'_>,
        service: JObject<'_>,
        path: JString<'_>,
    ) -> Option<Arc<Self>> {
        let path: String = env.get_string(&path).ok()?.into();
        let vm = env.get_java_vm().ok()?;
        let service = env.new_global_ref(service).ok()?;
        let host = Arc::new(Phone {
            vm: Arc::new(vm),
            service,
            input: OnceLock::new(),
            device: RwLock::new(None),
            underlay: RwLock::new(Underlay::default()),
            info: OnceLock::new(),
            core: OnceLock::new(),
            runtime: OnceLock::new(),
            delegated: AtomicBool::new(false),
            eco_ready: AtomicBool::new(false),
            eco_bridge: Mutex::new(None),
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .ok()?;
        let _ = host.runtime.set(runtime.handle().clone());
        let core = {
            let _enter = runtime.enter();
            Core::new(PathBuf::from(path), host.clone(), true).ok()?
        };
        let _ = host.core.set(Arc::downgrade(&core));
        let phone = host.clone();
        let log = core.log.clone();
        runtime.spawn_blocking(move || {
            let exit = phone.diagnostic("previousCoreExit");
            if !exit.is_empty() {
                log.record("WARN", "android", &exit);
            }
        });
        let watched = core.clone();
        let watched_host = host.clone();
        runtime.spawn(async move {
            watched.wait_stopped().await;
            if let Ok(mut env) = watched_host.vm.attach_current_thread() {
                let _ = env.call_method(watched_host.service.as_obj(), "coreExpired", "()V", &[]);
            }
        });
        Some(Arc::new(Self {
            core,
            phone: host,
            runtime: Some(runtime),
        }))
    }

    pub fn request(&self, request: &str) -> String {
        let Some(runtime) = self.runtime.as_ref() else {
            return r#"{"error":"not_connected"}"#.to_owned();
        };
        let bytes = runtime.block_on(ipc::dispatch_bytes(&self.core, request.as_bytes()));
        String::from_utf8(bytes).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn halt(&self) {
        self.core.stop();
    }

    pub fn network_changed(&self) {
        let core = self.core.clone();
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.spawn(async move {
                core.check_network().await;
            });
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.core.stop();
        if let Some(runtime) = self.runtime.take() {
            runtime.block_on(self.core.wait_stopped());
            runtime.shutdown_timeout(Duration::from_secs(3));
        }
    }
}
