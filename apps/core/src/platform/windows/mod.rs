mod tray;
mod tun;

pub use tray::tray;

use super::{DeviceInfo, Lan, Network, Platform, Tun, Underlay, datagram6, hash_machine_id};
use fesen_acl::{Cidr, VIRTUAL};
use fesen_proto::DeviceOs;
use socket2::Socket;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs, io,
    net::{Ipv4Addr, Ipv6Addr, UdpSocket},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawSocket,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicU32, Ordering},
    },
};
use tokio::sync::mpsc;
use tun::{Adapter, check, ipv4, nrpt, verify_wintun};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_CANCELLED, ERROR_INSUFFICIENT_BUFFER, GetLastError},
    NetworkManagement::{
        IpHelper::*,
        Ndis::{IfOperStatusUp, MediaConnectStateConnected},
    },
    Networking::WinSock::*,
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
    System::{
        Com::CoTaskMemFree,
        Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
        SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW},
        Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
    },
    UI::{
        Shell::{FOLDERID_LocalAppData, SE_ERR_ACCESSDENIED, SHGetKnownFolderPath, ShellExecuteW},
        WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL},
    },
};

pub fn data_dir() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_LocalAppData).map(|p| shell_path(&p).unwrap_or(p).join("fesen"))
}

pub fn should_autostart_connect() -> bool {
    data_dir()
        .ok()
        .and_then(|dir| crate::local::Local::load(&dir).ok())
        .is_some_and(|local| local.session.is_some() && local.auto_connect)
}

fn known_folder(id: &windows_sys::core::GUID) -> io::Result<PathBuf> {
    let mut raw = std::ptr::null_mut::<u16>();
    unsafe {
        let result = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut raw);
        let path = if result >= 0 && !raw.is_null() {
            let len = (0..).find(|i| *raw.add(*i) == 0).unwrap();
            Ok(PathBuf::from(OsString::from_wide(
                std::slice::from_raw_parts(raw, len),
            )))
        } else {
            Err(io::Error::from_raw_os_error(result))
        };
        CoTaskMemFree(raw.cast());
        path
    }
}

pub fn pin_profile(dir: &Path) -> io::Result<Vec<fs::File>> {
    let mut paths: Vec<_> = dir.ancestors().collect();
    paths.reverse();
    let mut handles = Vec::new();
    for path in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        if path == dir {
            match fs::create_dir(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        let share = if path == dir {
            FILE_SHARE_READ | FILE_SHARE_WRITE
        } else {
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        };
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = handle.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("unexpected profile location"));
        }
        handles.push(handle);
    }
    Ok(handles)
}

pub(super) fn os_dir(read: unsafe extern "system" fn(*mut u16, u32) -> u32) -> io::Result<PathBuf> {
    let mut out = [0u16; 1024];
    let size = unsafe { read(out.as_mut_ptr(), out.len() as u32) } as usize;
    if (1..out.len()).contains(&size) {
        Ok(OsString::from_wide(&out[..size]).into())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevateError {
    Location,
    Missing,
    Denied,
    Failed,
}

impl ElevateError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Location => "core_location",
            Self::Missing => "core_missing",
            Self::Denied => "uac_denied",
            Self::Failed => "not_connected",
        }
    }
}

fn check_regular_binary(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_file()
            && !meta.file_type().is_symlink()
            && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0
    })
}

pub fn verify_core(core_exe: &Path) -> Result<(PathBuf, PathBuf), ElevateError> {
    let dll = core_exe.with_file_name("wintun.dll");
    if !check_regular_binary(core_exe) || !check_regular_binary(&dll) {
        return Err(ElevateError::Missing);
    }
    let launch_core = shell_path(core_exe).map_err(|_| ElevateError::Location)?;
    let launch_dll = shell_path(&dll).map_err(|_| ElevateError::Location)?;
    verify_wintun(&launch_dll).map_err(|_| ElevateError::Missing)?;
    Ok((launch_core, launch_dll))
}

fn strip_verbatim_drive_units(units: &[u16]) -> Option<&[u16]> {
    // Strip `\\?\` only for local drive paths (`\\?\C:\...`); reject UNC/device namespaces.
    const PREFIX: [u16; 4] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
    ];
    if units.starts_with(&PREFIX) {
        let drive = *units.get(4)?;
        if units.get(5) == Some(&(b':' as u16))
            && units.get(6) == Some(&(b'\\' as u16))
            && u8::try_from(drive).is_ok_and(|b| b.is_ascii_alphabetic())
        {
            return Some(&units[4..]);
        }
        return None;
    }
    Some(units)
}

pub fn shell_path(path: &Path) -> io::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    let units: Vec<u16> = canonical.as_os_str().encode_wide().collect();
    let trimmed = strip_verbatim_drive_units(&units)
        .ok_or_else(|| io::Error::other("unsupported core path"))?;
    Ok(PathBuf::from(OsString::from_wide(trimmed)))
}

pub fn elevate(path: &Path) -> Result<(), ElevateError> {
    // ShellExecuteW does not accept `\\?\` extended-length paths from Path::canonicalize().
    let (launch, _) = verify_core(path)?;
    let dir = launch.parent().map(wide);
    let verb = wide("runas");
    let file = wide(&launch);
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            SW_HIDE,
        )
    } as isize;
    if code > 32 {
        Ok(())
    } else if code == SE_ERR_ACCESSDENIED as isize
        || unsafe { GetLastError() } == ERROR_CANCELLED
    {
        Err(ElevateError::Denied)
    } else {
        Err(ElevateError::Failed)
    }
}

pub fn launch_installer(installer: &Path, args: &str) -> Result<(), ElevateError> {
    if !check_regular_binary(installer) {
        return Err(ElevateError::Missing);
    }
    let launch = shell_path(installer).map_err(|_| ElevateError::Location)?;
    let dir = launch.parent().map(wide);
    let verb = wide("open");
    let file = wide(&launch);
    let params = wide(args);
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            SW_SHOWNORMAL,
        )
    } as isize;
    if code > 32 {
        Ok(())
    } else if code == SE_ERR_ACCESSDENIED as isize
        || unsafe { GetLastError() } == ERROR_CANCELLED
    {
        Err(ElevateError::Denied)
    } else {
        Err(ElevateError::Failed)
    }
}

fn process_name_for_pid(pid: u32, max_chars: usize) -> Option<String> {
    if pid <= 4 {
        return None;
    }
    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if proc_handle.is_null() {
        return None;
    }
    let mut path_buf = [0u16; 512];
    let mut len = path_buf.len() as u32;
    let ok =
        unsafe { QueryFullProcessImageNameW(proc_handle, 0, path_buf.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(proc_handle) };
    if ok == 0 || len == 0 {
        return None;
    }
    let full = OsString::from_wide(&path_buf[..len as usize]);
    let stem = Path::new(&full).file_stem()?.to_string_lossy();
    let trimmed = stem.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(max_chars).collect())
}

fn tcp_table_owner_pid(class: TCP_TABLE_CLASS) -> Option<Vec<MIB_TCPROW_OWNER_PID>> {
    let mut size: u32 = 0;
    let rc = unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            AF_INET as u32,
            class,
            0,
        )
    };
    if rc != ERROR_INSUFFICIENT_BUFFER
        || (size as usize) < std::mem::size_of::<MIB_TCPTABLE_OWNER_PID>()
    {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let rc = unsafe {
        GetExtendedTcpTable(
            buf.as_mut_ptr().cast(),
            &mut size,
            0,
            AF_INET as u32,
            class,
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let table = unsafe { &*buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>() };
    let count = table.dwNumEntries as usize;
    let max_rows = buf
        .len()
        .saturating_sub(std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table))
        / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), count.min(max_rows)) };
    Some(rows.to_vec())
}

fn windows_machine_guid() -> Option<String> {
    let subkey = wide("SOFTWARE\\Microsoft\\Cryptography");
    let value = wide("MachineGuid");
    let mut buf = [0u16; 128];
    let mut size = std::mem::size_of_val(&buf) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rc == 0 && size >= 2 {
        let len = (size as usize / 2).saturating_sub(1);
        let text = String::from_utf16_lossy(&buf[..len]);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn windows_computer_name() -> String {
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    let ok = unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) };
    if ok != 0 && len > 0 {
        let s = String::from_utf16_lossy(&buf[..len as usize]);
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(64).collect();
        }
    }
    "Windows".into()
}

fn physical_lan(row: &MIB_IF_ROW2) -> bool {
    // MIB_IF_ROW2.InterfaceAndOperStatusFlags.HardwareInterface.
    const HARDWARE_INTERFACE: u8 = 1;
    row.OperStatus == IfOperStatusUp
        && row.MediaConnectState == MediaConnectStateConnected
        && matches!(row.Type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)
        && row.InterfaceAndOperStatusFlags._bitfield & HARDWARE_INTERFACE != 0
}

fn reachable_gateway_mac(row: &MIB_IPNET_ROW2) -> Option<String> {
    // MIB_IPNET_ROW2.IsUnreachable is bit 1 of the Flags union.
    const IS_UNREACHABLE: u8 = 1 << 1;
    let mac = &row.PhysicalAddress[..6];
    (row.State == NlnsReachable
        && unsafe { row.Anonymous.Flags } & IS_UNREACHABLE == 0
        && row.PhysicalAddressLength == 6
        && mac[0] & 1 == 0
        && mac.iter().any(|&byte| byte != 0))
    .then(|| hex::encode(mac))
}

pub struct Windows {
    adapter: RwLock<Option<Adapter>>,
    own_index: AtomicU32,
    input: OnceLock<mpsc::Sender<Vec<u8>>>,
    dll: PathBuf,
    network: RwLock<Network>,
    gateway_macs: Mutex<HashMap<(u32, Ipv4Addr), String>>,
    device: OnceLock<DeviceInfo>,
    nrpt_lock: Arc<Mutex<bool>>,
}

impl Windows {
    pub fn new(dll: PathBuf) -> Self {
        let nrpt_lock = Arc::new(Mutex::new(false));
        let cleanup_lock = nrpt_lock.clone();
        let _ = std::thread::Builder::new()
            .name("fesen-nrpt-init".into())
            .spawn(move || {
                let mut cleaned = cleanup_lock.lock().unwrap();
                if !*cleaned {
                    let _ = nrpt(None);
                    *cleaned = true;
                }
            });
        Self {
            adapter: RwLock::new(None),
            own_index: AtomicU32::new(0),
            input: OnceLock::new(),
            dll,
            network: RwLock::new(Network::default()),
            gateway_macs: Mutex::new(HashMap::new()),
            device: OnceLock::new(),
            nrpt_lock,
        }
    }
}

impl Platform for Windows {
    fn device_info(&self) -> DeviceInfo {
        self.device
            .get_or_init(|| {
                let name = windows_computer_name();
                let seed = windows_machine_guid().unwrap_or_else(|| name.clone());
                DeviceInfo {
                    machine_id: hash_machine_id(DeviceOs::Windows, &seed),
                    os: DeviceOs::Windows,
                    name,
                }
            })
            .clone()
    }

    fn local_listeners(&self, target_ip: Ipv4Addr) -> Vec<(u16, Option<String>)> {
        let Some(rows) = tcp_table_owner_pid(TCP_TABLE_OWNER_PID_LISTENER) else {
            return Vec::new();
        };
        let mut pid_names: HashMap<u32, Option<String>> = HashMap::new();
        let mut found: BTreeMap<u16, Option<String>> = BTreeMap::new();
        for row in rows {
            let local_ip = Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
            if local_ip != Ipv4Addr::UNSPECIFIED && local_ip != target_ip {
                continue;
            }
            let port = u16::from_be(row.dwLocalPort as u16);
            if port == 0 || port >= 49152 || matches!(port, 135 | 139 | 5040 | 7680) {
                continue;
            }
            let pid = row.dwOwningPid;
            let entry = found.entry(port).or_insert(None);
            if entry.is_none() && pid > 4 {
                *entry = pid_names
                    .entry(pid)
                    .or_insert_with(|| process_name_for_pid(pid, 24))
                    .clone();
            }
        }
        found.into_iter().take(24).collect()
    }

    fn tcp_client_process(&self, src_port: u16) -> Option<String> {
        let rows = tcp_table_owner_pid(TCP_TABLE_OWNER_PID_CONNECTIONS)?;
        let self_pid = std::process::id();
        let pid = rows.iter().find_map(|row| {
            let port = u16::from_be(row.dwLocalPort as u16);
            (port == src_port && row.dwOwningPid > 4 && row.dwOwningPid != self_pid)
                .then_some(row.dwOwningPid)
        })?;
        process_name_for_pid(pid, 28)
    }

    fn network(&self) -> io::Result<Network> {
        let own = match self.own_index.load(Ordering::Acquire) {
            0 => None,
            idx => Some(idx),
        };
        let mut active_if = HashSet::new();
        let mut physical = HashMap::new();
        let mut loopback_if = HashSet::new();
        let mut if_metrics = HashMap::new();
        let mut routes = Vec::new();
        let mut gateways = Vec::new();
        let mut lans = BTreeMap::new();
        let mut ips = Vec::new();
        unsafe {
            let mut if_table = std::ptr::null_mut::<MIB_IF_TABLE2>();
            check(GetIfTable2(&mut if_table))?;
            for row in std::slice::from_raw_parts(
                (*if_table).Table.as_ptr(),
                (*if_table).NumEntries as usize,
            ) {
                if Some(row.InterfaceIndex) == own
                    || row.OperStatus != IfOperStatusUp
                    || matches!(row.Type, IF_TYPE_PROP_VIRTUAL | IF_TYPE_TUNNEL)
                {
                    continue;
                }
                if row.Type == IF_TYPE_SOFTWARE_LOOPBACK {
                    loopback_if.insert(row.InterfaceIndex);
                } else {
                    active_if.insert(row.InterfaceIndex);
                    if physical_lan(row) && row.InterfaceLuid.Value != 0 {
                        physical.insert(row.InterfaceIndex, row.InterfaceLuid.Value);
                    }
                }
            }
            FreeMibTable(if_table.cast());

            let mut ip_if_table = std::ptr::null_mut::<MIB_IPINTERFACE_TABLE>();
            if GetIpInterfaceTable(AF_INET, &mut ip_if_table) == 0 && !ip_if_table.is_null() {
                for row in std::slice::from_raw_parts(
                    (*ip_if_table).Table.as_ptr(),
                    (*ip_if_table).NumEntries as usize,
                ) {
                    if_metrics.insert(row.InterfaceIndex, row.Metric);
                }
                FreeMibTable(ip_if_table.cast());
            }

            let mut table = std::ptr::null_mut::<MIB_IPFORWARD_TABLE2>();
            check(GetIpForwardTable2(AF_INET, &mut table))?;
            for r in
                std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize)
            {
                if Some(r.InterfaceIndex) == own {
                    continue;
                }
                let is_active = active_if.contains(&r.InterfaceIndex);
                let is_loopback = loopback_if.contains(&r.InterfaceIndex);
                if !is_active && !is_loopback {
                    continue;
                }
                let prefix = r.DestinationPrefix;
                let Ok(cidr) = Cidr::new(ipv4(prefix.Prefix), prefix.PrefixLength) else {
                    continue;
                };
                if cidr.ip.is_multicast()
                    || cidr.ip == Ipv4Addr::BROADCAST
                    || (cidr.ip.is_link_local() && cidr.prefix >= 16)
                    || (cidr.prefix > 0 && cidr.prefix < 8)
                {
                    continue;
                }
                // Missing interface cost makes overlapping route choices
                // unreliable. Keep transport usable, but grant no LAN identity.
                if !if_metrics.contains_key(&r.InterfaceIndex) && is_active {
                    physical.clear();
                    lans.clear();
                }
                let metric = if_metrics
                    .get(&r.InterfaceIndex)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(r.Metric);
                routes.push(Underlay {
                    cidr,
                    index: r.InterfaceIndex,
                    metric,
                });
                if is_active && cidr.prefix == 0 {
                    let gateway = ipv4(r.NextHop);
                    gateways.push((r.InterfaceIndex, gateway));
                    // Windows can reuse an interface index across the table reads.
                    // Require the same LUID for the route, address and neighbor.
                    if physical.get(&r.InterfaceIndex) == Some(&r.InterfaceLuid.Value)
                        && !r.Loopback
                    {
                        lans.insert(
                            (r.InterfaceIndex, gateway),
                            Lan {
                                index: r.InterfaceIndex,
                                gateway,
                                mac: None,
                                addresses: Vec::new(),
                            },
                        );
                    }
                }
            }
            FreeMibTable(table.cast());
            let mut table = std::ptr::null_mut::<MIB_UNICASTIPADDRESS_TABLE>();
            check(GetUnicastIpAddressTable(AF_INET, &mut table))?;
            for row in
                std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize)
            {
                let ip = ipv4(row.Address);
                if row.DadState == IpDadStatePreferred
                    && active_if.contains(&row.InterfaceIndex)
                    && !ip.is_loopback()
                    && !ip.is_link_local()
                    && !VIRTUAL.contains(ip)
                {
                    ips.push(ip);
                    if physical.get(&row.InterfaceIndex) == Some(&row.InterfaceLuid.Value)
                        && fesen_acl::valid_target_ip(ip)
                    {
                        for lan in lans.values_mut().filter(|lan| lan.index == row.InterfaceIndex) {
                            lan.addresses.push(ip);
                        }
                    }
                }
            }
            FreeMibTable(table.cast());
            let mut table = std::ptr::null_mut::<MIB_IPNET_TABLE2>();
            let mut macs = Vec::new();
            if GetIpNetTable2(AF_INET, &mut table) == 0 && !table.is_null() {
                for row in std::slice::from_raw_parts(
                    (*table).Table.as_ptr(),
                    (*table).NumEntries as usize,
                ) {
                    let ip = ipv4(row.Address);
                    if physical.get(&row.InterfaceIndex) == Some(&row.InterfaceLuid.Value)
                        && fesen_acl::valid_target_ip(ip)
                        && let Some(lan) = lans.get_mut(&(row.InterfaceIndex, ip))
                    {
                        lan.mac = reachable_gateway_mac(row);
                    }
                    let mac_len = row.PhysicalAddressLength as usize;
                    if gateways.contains(&(row.InterfaceIndex, ip))
                        && (1..=32).contains(&mac_len)
                        && row.PhysicalAddress[..mac_len].iter().any(|&b| b != 0)
                    {
                        macs.push((
                            row.InterfaceIndex,
                            ip,
                            hex::encode(&row.PhysicalAddress[..mac_len]),
                        ));
                    }
                }
                FreeMibTable(table.cast());
            }
            gateways.sort_unstable();
            ips.sort_unstable();
            ips.dedup();
            for lan in lans.values_mut() {
                lan.addresses.sort_unstable();
                lan.addresses.dedup();
            }
            {
                // Cached MACs smooth transport marker churn only. Never use them
                // as evidence for restoring a share on the current network.
                let prev_ips = self.network.read().unwrap().addresses.clone();
                let mut cache = self.gateway_macs.lock().unwrap();
                if ips != prev_ips || gateways.is_empty() {
                    cache.clear();
                } else {
                    cache.retain(|k, _| gateways.contains(k));
                }
                for (idx, gw_ip, mac) in &macs {
                    cache.insert((*idx, *gw_ip), mac.clone());
                }
                for &(idx, gw_ip) in &gateways {
                    if !macs.iter().any(|(i, ip, _)| *i == idx && *ip == gw_ip)
                        && let Some(prev_mac) = cache.get(&(idx, gw_ip))
                    {
                        macs.push((idx, gw_ip, prev_mac.clone()));
                    }
                }
            }
            macs.sort_unstable();
            routes.sort_unstable_by_key(|r| (r.cidr.ip, r.cidr.prefix, r.metric, r.index));
            routes.dedup();
            let marker = if gateways.is_empty() {
                String::new()
            } else {
                format!("{gateways:?}/{macs:?}")
            };
            let info = Network {
                routes,
                marker,
                lans: lans.into_values().collect(),
                addresses: ips,
                ..Network::default()
            };
            *self.network.write().unwrap() = info.clone();
            Ok(info)
        }
    }

    fn protect(&self, socket: &Socket, target: Option<Ipv4Addr>) -> io::Result<()> {
        let index = self.network.read().unwrap().bind_index(target);
        if index == 0 {
            return Err(io::Error::other("no underlay"));
        }
        let index = index.to_be();
        if unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                IPPROTO_IP,
                IP_UNICAST_IF,
                (&index as *const u32).cast(),
                std::mem::size_of_val(&index) as i32,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
        }
    }

    fn ipv6_addresses(&self) -> Vec<Ipv6Addr> {
        let index = self.network.read().unwrap().bind_index(None);
        if index == 0 {
            return Vec::new();
        }
        let mut addresses = Vec::new();
        unsafe {
            let mut table = std::ptr::null_mut::<MIB_UNICASTIPADDRESS_TABLE>();
            if GetUnicastIpAddressTable(AF_INET6, &mut table) == 0 && !table.is_null() {
                for row in std::slice::from_raw_parts(
                    (*table).Table.as_ptr(),
                    (*table).NumEntries as usize,
                ) {
                    if row.InterfaceIndex != index || row.DadState != IpDadStatePreferred {
                        continue;
                    }
                    let ip = Ipv6Addr::from(row.Address.Ipv6.sin6_addr.u.Byte);
                    if (ip.octets()[0] & 0xe0) == 0x20 {
                        addresses.push(ip);
                    }
                }
                FreeMibTable(table.cast());
            }
        }
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    fn ipv6_udp(&self) -> Option<(UdpSocket, Vec<Ipv6Addr>)> {
        let index = self.network.read().unwrap().bind_index(None);
        if index == 0 {
            return None;
        }
        let addresses = self.ipv6_addresses();
        if addresses.is_empty() {
            return None;
        }
        let socket = datagram6(|sock| {
            // WinSock IPV6_UNICAST_IF takes host byte order (unlike IP_UNICAST_IF).
            if unsafe {
                setsockopt(
                    sock.as_raw_socket() as usize,
                    IPPROTO_IPV6,
                    IPV6_UNICAST_IF,
                    (&index as *const u32).cast(),
                    std::mem::size_of_val(&index) as i32,
                )
            } == 0
            {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
            }
        })
        .ok()?;
        Some((socket, addresses))
    }

    fn access_ready(&self) -> bool {
        // A publisher needs no adapter. Never block a status poll behind
        // adapter setup or NRPT; the route worker checks the reader on apply.
        match self.adapter.try_read() {
            Ok(active) => active.as_ref().is_none_or(Adapter::reader_alive),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(std::sync::TryLockError::Poisoned(_)) => false,
        }
    }

    fn apply(&self, tun: &Tun) -> io::Result<()> {
        let mut active = self.adapter.write().unwrap();
        if active
            .as_ref()
            .is_some_and(|a| a.config.address != tun.address || !a.reader_alive())
        {
            drop(active.take());
            self.own_index.store(0, Ordering::Release);
        }
        let Some(ip) = tun.address else { return Ok(()) };
        if active.is_none() {
            let input = self
                .input
                .get()
                .cloned()
                .ok_or_else(|| io::Error::other("packet input closed"))?;
            let created = Adapter::create(
                &self.dll,
                ip,
                &self.own_index,
                input,
                self.nrpt_lock.clone(),
            )?;
            *active = Some(created);
        }
        let adapter = active.as_mut().unwrap();
        let result = adapter.sync(tun);
        if result.is_err() {
            drop(active.take());
            self.own_index.store(0, Ordering::Release);
        }
        result
    }

    fn write_packet(&self, bytes: &[u8]) {
        if let Some(adapter) = self.adapter.read().unwrap().as_ref() {
            adapter.write_packet(bytes);
        }
    }

    fn set_input(&self, input: mpsc::Sender<Vec<u8>>) {
        let _ = self.input.set(input);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ElevateError, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IF_TYPE_TUNNEL, IfOperStatusUp,
        MIB_IF_ROW2, MIB_IF_ROW2_0, MIB_IPNET_ROW2, MediaConnectStateConnected, NlnsDelay,
        NlnsIncomplete, NlnsPermanent, NlnsProbe, NlnsReachable, NlnsStale, NlnsUnreachable,
        physical_lan, reachable_gateway_mac, strip_verbatim_drive_units, verify_core,
    };
    use std::fs;
    use tempfile::tempdir;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn only_connected_hardware_adapters_supply_lan_evidence() {
        let mut row = MIB_IF_ROW2 {
            Type: IF_TYPE_ETHERNET_CSMACD,
            InterfaceAndOperStatusFlags: MIB_IF_ROW2_0 { _bitfield: 1 },
            OperStatus: IfOperStatusUp,
            MediaConnectState: MediaConnectStateConnected,
            ..Default::default()
        };
        assert!(physical_lan(&row));
        row.Type = IF_TYPE_IEEE80211;
        assert!(physical_lan(&row));
        row.Type = IF_TYPE_TUNNEL;
        assert!(!physical_lan(&row));
        row.Type = IF_TYPE_ETHERNET_CSMACD;
        row.InterfaceAndOperStatusFlags._bitfield = 0;
        assert!(!physical_lan(&row));
    }

    #[test]
    fn gateway_evidence_requires_a_current_reachable_unicast_mac() {
        let mut row = MIB_IPNET_ROW2 {
            PhysicalAddressLength: 6,
            ..Default::default()
        };
        row.PhysicalAddress[..6].copy_from_slice(&[2, 0, 0, 0, 0xab, 0xcd]);
        for state in [NlnsIncomplete, NlnsUnreachable, NlnsDelay, NlnsProbe, NlnsPermanent, NlnsStale] {
            row.State = state;
            assert!(reachable_gateway_mac(&row).is_none());
        }
        row.State = NlnsReachable;
        assert_eq!(reachable_gateway_mac(&row).as_deref(), Some("02000000abcd"));
        row.Anonymous.Flags = 2;
        assert!(reachable_gateway_mac(&row).is_none());
        row.Anonymous.Flags = 0;
        row.PhysicalAddressLength = 8;
        assert!(reachable_gateway_mac(&row).is_none());
        row.PhysicalAddressLength = 6;
        row.PhysicalAddress[0] = 1;
        assert!(reachable_gateway_mac(&row).is_none());
        row.PhysicalAddress.fill(0);
        assert!(reachable_gateway_mac(&row).is_none());
    }

    #[test]
    fn strip_verbatim_drive_units_accepts_only_drive_and_plain_paths() {
        assert_eq!(
            strip_verbatim_drive_units(&utf16(r"\\?\C:\Program Files\Fesen\fesen-core.exe")),
            Some(utf16(r"C:\Program Files\Fesen\fesen-core.exe").as_slice())
        );
        assert_eq!(
            strip_verbatim_drive_units(&utf16(r"C:\Program Files\Fesen\fesen-core.exe")),
            Some(utf16(r"C:\Program Files\Fesen\fesen-core.exe").as_slice())
        );
        assert_eq!(
            strip_verbatim_drive_units(&utf16(r"\\?\UNC\server\share\fesen-core.exe")),
            None
        );
        assert_eq!(
            strip_verbatim_drive_units(&utf16(r"\\?\Volume{1234}\Fesen\fesen-core.exe")),
            None
        );
    }

    #[test]
    fn verify_core_rejects_missing_or_corrupt_sibling_binaries() {
        let dir = tempdir().unwrap();
        let core = dir.path().join("fesen-core.exe");
        assert_eq!(verify_core(&core), Err(ElevateError::Missing));

        fs::write(&core, b"stub").unwrap();
        assert_eq!(verify_core(&core), Err(ElevateError::Missing));

        fs::write(dir.path().join("wintun.dll"), b"bad-dll").unwrap();
        assert_eq!(verify_core(&core), Err(ElevateError::Missing));
    }
}
