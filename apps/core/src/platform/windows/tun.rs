use super::{os_dir, wide};
use crate::platform::{MTU, Tun};
use fesen_acl::Cidr;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs, io,
    net::Ipv4Addr,
    os::windows::process::CommandExt,
    path::Path,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_NOT_FOUND, ERROR_OBJECT_ALREADY_EXISTS,
    },
    NetworkManagement::IpHelper::*,
    Networking::WinSock::*,
    System::{
        Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
            RegGetValueW, RegOpenKeyExW,
        },
        SystemInformation::GetSystemDirectoryW,
    },
};

const NRPT: &str = "fesen .fesen resolver";
const NO_WINDOW: u32 = 0x0800_0000;
const ADAPTER_GUID: u128 = 0x7a9b_c210_4e35_4d1a_9f82_0f3e_5e1a_0001;
// Explicit low priority metric so Windows does not rank 100Gbps Wintun ahead of physical NICs.
const TUN_METRIC: u32 = 500;
const WINTUN_SHA256: [u8; 32] = [
    0xe5, 0xda, 0x84, 0x47, 0xdc, 0x2c, 0x32, 0x0e, 0xdc, 0x0f, 0xc5, 0x2f, 0xa0, 0x18, 0x85,
    0xc1, 0x03, 0xde, 0x8c, 0x11, 0x84, 0x81, 0xf6, 0x83, 0x64, 0x3c, 0xac, 0xc3, 0x22, 0x0d,
    0xaf, 0xce,
];

pub(super) fn verify_wintun(dll: &Path) -> io::Result<()> {
    let bytes = fs::read(dll)?;
    if Sha256::digest(&bytes).as_slice() != WINTUN_SHA256 {
        return Err(io::Error::other("wintun checksum mismatch"));
    }
    Ok(())
}

pub(super) fn check(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

pub(super) fn address(ip: Ipv4Addr) -> SOCKADDR_INET {
    SOCKADDR_INET {
        Ipv4: SOCKADDR_IN {
            sin_family: AF_INET,
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes(ip.octets()),
                },
            },
            ..SOCKADDR_IN::default()
        },
    }
}

pub(super) fn ipv4(address: SOCKADDR_INET) -> Ipv4Addr {
    Ipv4Addr::from(unsafe { address.Ipv4.sin_addr.S_un.S_addr }.to_ne_bytes())
}

fn route_row(index: u32, cidr: Cidr) -> MIB_IPFORWARD_ROW2 {
    let mut route = MIB_IPFORWARD_ROW2::default();
    unsafe {
        InitializeIpForwardEntry(&mut route);
    }
    route.InterfaceIndex = index;
    route.DestinationPrefix = IP_ADDRESS_PREFIX {
        Prefix: address(cidr.ip),
        PrefixLength: cidr.prefix,
    };
    route.NextHop = address(Ipv4Addr::UNSPECIFIED);
    route.Metric = 0;
    route.Protocol = MIB_IPPROTO_NETMGMT;
    route
}

/// Inspect the local NRPT registry store before spawning PowerShell so startup
/// incurs zero subprocess or DNS-cache churn when no stale `.fesen` rule exists.
fn has_fesen_nrpt_rule() -> Option<bool> {
    let base = wide("SYSTEM\\CurrentControlSet\\Services\\Dnscache\\Parameters\\DnsPolicyConfig");
    let comment_val = wide("Comment");
    let mut root = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, base.as_ptr(), 0, KEY_READ, &mut root) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Some(false);
    }
    if rc != 0 {
        return None;
    }
    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
    let _guard = KeyGuard(root);
    let mut index = 0u32;
    let mut name_buf = [0u16; 256];
    let mut val_buf = [0u16; 256];
    loop {
        let mut name_len = (name_buf.len() - 1) as u32;
        let rc = unsafe {
            RegEnumKeyExW(
                root,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc == ERROR_NO_MORE_ITEMS {
            return Some(false);
        }
        if rc != 0 {
            return None;
        }
        index = index.saturating_add(1);
        name_buf[(name_len as usize).min(name_buf.len() - 1)] = 0;
        let mut size = std::mem::size_of_val(&val_buf) as u32;
        let vrc = unsafe {
            RegGetValueW(
                root,
                name_buf.as_ptr(),
                comment_val.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                val_buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if vrc == 0 && size >= 2 {
            let len = (size as usize / 2).saturating_sub(1);
            if String::from_utf16_lossy(&val_buf[..len]).trim() == NRPT {
                return Some(true);
            }
        }
    }
}

pub(super) fn nrpt(dns: Option<Ipv4Addr>) -> io::Result<()> {
    if dns.is_none() && has_fesen_nrpt_rule() == Some(false) {
        return Ok(());
    }
    let power = os_dir(GetSystemDirectoryW)?.join("WindowsPowerShell/v1.0/powershell.exe");
    let mut script = format!(
        "$ErrorActionPreference='Stop'; $dirty=$false; $rules=@(Get-DnsClientNrptRule | Where-Object {{ $_.Comment -eq '{NRPT}' }}); if ($rules.Count -gt 0) {{ $rules | Remove-DnsClientNrptRule -Force; $dirty=$true }};"
    );
    if let Some(dns) = dns {
        script.push_str(&format!(
            "Add-DnsClientNrptRule -Namespace '.fesen' -NameServers '{dns}' -DisplayName 'Fesen' -Comment '{NRPT}' | Out-Null; $dirty=$true;"
        ));
    }
    script.push_str(
        "if ($dirty) { Clear-DnsClientCache -ErrorAction SilentlyContinue | Out-Null; }",
    );
    let status = Command::new(power)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(NO_WINDOW)
        .output()?
        .status;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("split DNS rule failed"))
    }
}

fn retry_not_found(mut op: impl FnMut() -> u32) -> io::Result<()> {
    // Windows tcpip.sys binds IPv4 to a freshly created Wintun adapter asynchronously;
    // wait briefly for ERROR_NOT_FOUND (1168) instead of tearing down and recreating the adapter.
    for attempt in 0..30 {
        let rc = op();
        if rc == 0 {
            return Ok(());
        }
        if rc != ERROR_NOT_FOUND || attempt == 29 {
            return check(rc);
        }
        std::thread::sleep(Duration::from_millis(if attempt < 5 { 20 } else { 50 }));
    }
    unreachable!()
}

fn configure_interface(index: u32, mtu: u32) -> io::Result<()> {
    let mut row = MIB_IPINTERFACE_ROW::default();
    retry_not_found(|| unsafe {
        InitializeIpInterfaceEntry(&mut row);
        row.Family = AF_INET;
        row.InterfaceIndex = index;
        let rc = GetIpInterfaceEntry(&mut row);
        if rc != 0 {
            return rc;
        }
        row.SitePrefixLength = 0;
        row.NlMtu = mtu;
        row.UseAutomaticMetric = false;
        row.Metric = TUN_METRIC;
        SetIpInterfaceEntry(&mut row)
    })
}

pub(super) struct Adapter {
    session: Arc<wintun::Session>,
    reader: Option<std::thread::JoinHandle<()>>,
    index: u32,
    pub(super) config: Tun,
    nrpt_lock: Arc<Mutex<bool>>,
}

impl Adapter {
    pub(super) fn reader_alive(&self) -> bool {
        self.reader.as_ref().is_some_and(|reader| !reader.is_finished())
    }

    pub(super) fn create(
        dll: &Path,
        ip: Ipv4Addr,
        own_index: &AtomicU32,
        input: mpsc::Sender<Vec<u8>>,
        nrpt_lock: Arc<Mutex<bool>>,
    ) -> io::Result<Self> {
        verify_wintun(dll)?;
        let network = unsafe { wintun::load_from_path(dll) }.map_err(io::Error::other)?;
        let mut last_err = None;
        let mut created_adapter = None;
        for attempt in 0..8 {
            match wintun::Adapter::create(&network, "Fesen", "Fesen", Some(ADAPTER_GUID)) {
                Ok(adapter) => {
                    created_adapter = Some(adapter);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 7 {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
        let adapter = created_adapter.ok_or_else(|| {
            io::Error::other(
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "failed to create adapter".into()),
            )
        })?;
        let index = adapter.get_adapter_index().map_err(io::Error::other)?;
        own_index.store(index, Ordering::Release);
        let setup = (|| -> io::Result<Self> {
            configure_interface(index, MTU as u32)?;
            let mut row = MIB_UNICASTIPADDRESS_ROW::default();
            unsafe {
                InitializeUnicastIpAddressEntry(&mut row);
            }
            row.InterfaceIndex = index;
            row.Address = address(ip);
            row.OnLinkPrefixLength = 32;
            retry_not_found(|| {
                let ip_rc = unsafe { CreateUnicastIpAddressEntry(&row) };
                if ip_rc == ERROR_OBJECT_ALREADY_EXISTS {
                    0
                } else {
                    ip_rc
                }
            })?;
            let session = Arc::new(
                adapter
                    .start_session(4 * 1024 * 1024)
                    .map_err(io::Error::other)?,
            );
            drop(adapter);
            let source = session.clone();
            let reader = std::thread::Builder::new()
                .name("fesen-wintun".into())
                .spawn(move || {
                    while let Ok(packet) = source.receive_blocking() {
                        let _ = input.try_send(packet.bytes().to_vec());
                    }
                })?;
            Ok(Self {
                session,
                reader: Some(reader),
                index,
                config: Tun {
                    address: Some(ip),
                    ..Tun::default()
                },
                nrpt_lock,
            })
        })();
        if setup.is_err() {
            own_index.store(0, Ordering::Release);
        }
        setup
    }

    pub(super) fn sync(&mut self, tun: &Tun) -> io::Result<()> {
        let desired: HashSet<Cidr> = tun.routes.iter().copied().collect();
        for route in &self.config.routes {
            if !desired.contains(route) {
                unsafe {
                    DeleteIpForwardEntry2(&route_row(self.index, *route));
                }
            }
        }
        self.config.routes.retain(|r| desired.contains(r));
        let mut installed: HashSet<Cidr> = self.config.routes.iter().copied().collect();
        for route in &tun.routes {
            if installed.insert(*route) {
                retry_not_found(|| {
                    let rc = unsafe { CreateIpForwardEntry2(&route_row(self.index, *route)) };
                    if rc == ERROR_OBJECT_ALREADY_EXISTS {
                        0
                    } else {
                        rc
                    }
                })?;
                self.config.routes.push(*route);
            }
        }
        if self.config.dns != tun.dns {
            let mut cleaned = self.nrpt_lock.lock().unwrap();
            nrpt(tun.dns)?;
            *cleaned = true;
            self.config.dns = tun.dns;
        }
        // Fail through the normal route-worker backoff if the replacement
        // reader already exited while the routes or DNS were being installed.
        if !self.reader_alive() {
            return Err(io::Error::other("Wintun reader exited during setup"));
        }
        Ok(())
    }

    pub(super) fn write_packet(&self, bytes: &[u8]) {
        if let Ok(mut packet) = self.session.allocate_send_packet(bytes.len() as u16) {
            packet.bytes_mut().copy_from_slice(bytes);
            self.session.send_packet(packet);
        }
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        for route in &self.config.routes {
            unsafe {
                DeleteIpForwardEntry2(&route_row(self.index, *route));
            }
        }
        if self.config.dns.is_some() {
            let mut cleaned = self.nrpt_lock.lock().unwrap();
            let _ = nrpt(None);
            *cleaned = true;
        }
        let _ = self.session.shutdown();
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn retry_not_found_recovers_from_transient_1168_and_stops_on_other_errors() {
        let attempts = Cell::new(0u32);
        let res = retry_not_found(|| {
            let n = attempts.get() + 1;
            attempts.set(n);
            if n < 3 { ERROR_NOT_FOUND } else { 0 }
        });
        assert!(res.is_ok());
        assert_eq!(attempts.get(), 3);

        let other_attempts = Cell::new(0u32);
        let err = retry_not_found(|| {
            other_attempts.set(other_attempts.get() + 1);
            5 // ERROR_ACCESS_DENIED
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5));
        assert_eq!(other_attempts.get(), 1);
    }
}
