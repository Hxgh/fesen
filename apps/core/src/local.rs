use crate::{platform::{LanKey, Network}, routing::Label};
use fesen_proto::{CERT_NAME, Code, LocalMapping, Open, Publication, ShareScope};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{self, Write},
    net::SocketAddrV4,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone)]
struct ShareAuthorization {
    network: String,
    local_target: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lan: Option<LanKey>,
}

impl ShareAuthorization {
    fn capture(share: &Publication, net: &Network) -> Self {
        let mut local_target = false;
        let mut network = String::new();
        let mut lan = None;
        if let Some(ip) = share.single_ip() {
            let ip = if share.follow_local {
                let Some(current) = net.unique_local_ipv4() else {
                    return Self { network, local_target, lan };
                };
                current
            } else {
                ip
            };
            local_target = net.addresses.contains(&ip);
            lan = net.share_lan(&[fesen_acl::Range { start: ip, end: ip }]);
        } else if !net.addresses.iter().any(|ip| share.rules.ips.iter().any(|r| r.contains(*ip))) {
            lan = net.share_lan(&share.rules.ips);
        }
        // Android provides a boot-scoped network handle, not a gateway MAC.
        // Never fall back to desktop transport markers or their cached ARP data.
        if net.lans.is_empty() && (!net.marker.contains('/') || net.marker.starts_with("android:")) {
            network.clone_from(&net.marker);
        }
        Self { network, local_target, lan }
    }

    fn permits(&self, share: &Publication, net: &Network) -> bool {
        let current = Self::capture(share, net);
        if !net.known() || self.local_target != current.local_target {
            return false;
        }
        if let Some(lan) = self.lan {
            return current.lan == Some(lan);
        }
        if self.network != net.marker {
            return false;
        }
        if !current.network.is_empty() {
            return true;
        }
        // A pre-upgrade marker can be migrated only when it is an exact
        // match and the single gateway's hardware address is verified now.
        current.lan.is_some() && net.lans.len() == 1
            && net.lans[0].mac.as_ref().is_some_and(|mac| {
                self.network.split_once('/').is_some_and(|(_, old)| old.contains(mac))
            })
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct AccountConfig {
    pub shares: Vec<Publication>,
    pub labels: Vec<Label>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwards: Vec<LocalMapping>,
    // Legacy active_shares + share_network cannot prove the network of each rule.
    // Keep those rules, but require an explicit activation before auto-restoring.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    share_authorizations: BTreeMap<String, ShareAuthorization>,
    #[serde(default = "default_true")]
    pub cloud_backup: bool,
    #[serde(default, skip_serializing_if = "ShareScope::is_group")]
    pub default_scope: ShareScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty_prefs: Vec<String>,
}

impl Default for AccountConfig {
    fn default() -> Self {
        Self {
            shares: Vec::new(),
            labels: Vec::new(),
            forwards: Vec::new(),
            share_authorizations: BTreeMap::new(),
            cloud_backup: true,
            default_scope: ShareScope::Group,
            dirty_prefs: Vec::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Local {
    pub server: String,
    pub identities: BTreeMap<String, Identity>,
    pub session: Option<Login>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default = "default_true")]
    pub auto_connect: bool,
    #[serde(default = "default_true")]
    pub auto_share: bool,
    pub accounts: BTreeMap<String, AccountConfig>,
    // Legacy flat fields retained solely for automatic one-time migration from older device.json.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<Publication>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<Label>,
}

impl Default for Local {
    fn default() -> Self {
        Self {
            server: String::new(),
            identities: BTreeMap::new(),
            session: None,
            device_name: None,
            auto_connect: true,
            auto_share: true,
            accounts: BTreeMap::new(),
            shares: Vec::new(),
            labels: Vec::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Login {
    pub member: String,
    pub token: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Identity {
    pub cert: Vec<u8>,
    key: Vec<u8>,
}

impl Identity {
    pub fn new() -> Result<Self, Code> {
        let cert = rcgen::generate_simple_self_signed(vec![CERT_NAME.to_owned()])
            .map_err(|_| Code::Internal)?;
        Ok(Self {
            cert: cert.cert.der().to_vec(),
            key: cert.signing_key.serialize_der(),
        })
    }

    pub fn chain(&self) -> Vec<CertificateDer<'static>> {
        vec![CertificateDer::from(self.cert.clone())]
    }

    pub fn key(&self) -> PrivateKeyDer<'static> {
        PrivatePkcs8KeyDer::from(self.key.clone()).into()
    }
}

pub fn private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

pub fn private_file() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
}

fn vetted(file: fs::File) -> io::Result<fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || info.nNumberOfLinks != 1 {
            return Err(io::Error::other("unexpected local state link"));
        }
    }
    Ok(file)
}

pub(crate) fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", hex::encode(rand::random::<[u8; 8]>())));
    let result = (|| {
        let mut f = private_file().create_new(true).write(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        #[cfg(windows)]
        {
            for attempt in 0..3 {
                match fs::rename(&tmp, path) {
                    Ok(()) => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt < 2 => {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

impl Local {
    pub fn load(dir: &Path) -> io::Result<Self> {
        use io::Read;
        match private_file()
            .read(true)
            .open(dir.join("device.json"))
            .and_then(vetted)
            .and_then(|mut f| {
                let mut bytes = Vec::new();
                f.read_to_end(&mut bytes)?;
                Ok(bytes)
            }) {
            Ok(bytes) => {
                let mut local: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                local.migrate_legacy();
                Ok(local)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn migrate_legacy(&mut self) {
        if self.shares.is_empty() && self.labels.is_empty() {
            return;
        }
        let target = self.session.as_ref().map(|s| s.member.clone()).or_else(|| {
            (self.identities.len() == 1)
                .then(|| self.identities.keys().next().cloned())
                .flatten()
        });
        if let Some(member) = target {
            self.migrate_to_member(&member);
        }
    }

    pub fn migrate_to_member(&mut self, member: &str) {
        if self.shares.is_empty() && self.labels.is_empty() {
            return;
        }
        let entry = self.accounts.entry(member.to_owned()).or_default();
        if entry.shares.is_empty() {
            entry.shares = std::mem::take(&mut self.shares);
        } else {
            self.shares.clear();
        }
        if entry.labels.is_empty() {
            entry.labels = std::mem::take(&mut self.labels);
        } else {
            self.labels.clear();
        }
    }

    pub fn active_member(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.member.as_str())
    }

    pub fn shares(&self) -> &[Publication] {
        self.active_member()
            .and_then(|m| self.accounts.get(m))
            .map_or(&[], |a| a.shares.as_slice())
    }

    pub fn shares_mut(&mut self) -> Result<&mut Vec<Publication>, Code> {
        let member = self
            .active_member()
            .ok_or(Code::Unauthorized)?
            .to_owned();
        Ok(&mut self.accounts.entry(member).or_default().shares)
    }

    pub fn labels(&self) -> &[Label] {
        self.active_member()
            .and_then(|m| self.accounts.get(m))
            .map_or(&[], |a| a.labels.as_slice())
    }

    pub fn labels_mut(&mut self) -> Result<&mut Vec<Label>, Code> {
        let member = self
            .active_member()
            .ok_or(Code::Unauthorized)?
            .to_owned();
        Ok(&mut self.accounts.entry(member).or_default().labels)
    }

    pub fn forwards(&self) -> &[LocalMapping] {
        self.active_member()
            .and_then(|m| self.accounts.get(m))
            .map_or(&[], |a| a.forwards.as_slice())
    }

    pub fn forwards_mut(&mut self) -> Result<&mut Vec<LocalMapping>, Code> {
        let member = self
            .active_member()
            .ok_or(Code::Unauthorized)?
            .to_owned();
        Ok(&mut self.accounts.entry(member).or_default().forwards)
    }

    pub fn cloud_backup(&self) -> bool {
        self.active_member()
            .and_then(|m| self.accounts.get(m))
            .is_none_or(|a| a.cloud_backup)
    }

    pub fn set_cloud_backup(&mut self, enabled: bool) -> Result<(), Code> {
        let member = self
            .active_member()
            .ok_or(Code::Unauthorized)?
            .to_owned();
        self.accounts.entry(member).or_default().cloud_backup = enabled;
        Ok(())
    }

    pub fn default_scope(&self) -> ShareScope {
        self.active_member()
            .and_then(|m| self.accounts.get(m))
            .map_or(ShareScope::Group, |a| a.default_scope.clone())
    }

    pub fn set_default_scope(&mut self, scope: ShareScope) -> Result<(), Code> {
        if !matches!(scope, ShareScope::Group | ShareScope::SelfOnly) {
            return Err(Code::Invalid);
        }
        let member = self
            .active_member()
            .ok_or(Code::Unauthorized)?
            .to_owned();
        self.accounts.entry(member).or_default().default_scope = scope;
        Ok(())
    }

    pub fn dirty_prefs(&self) -> &[String] {
        self.active_member()
            .and_then(|m| self.accounts.get(m))
            .map_or(&[], |a| a.dirty_prefs.as_slice())
    }

    pub fn mark_pref_dirty(&mut self, service: &str) {
        let Some(member) = self.active_member().map(str::to_owned) else {
            return;
        };
        let entry = self.accounts.entry(member).or_default();
        if !entry.dirty_prefs.iter().any(|s| s == service) && entry.dirty_prefs.len() < 256 {
            entry.dirty_prefs.push(service.to_owned());
        }
    }

    pub fn clear_dirty_prefs(&mut self) {
        if let Some(member) = self.active_member().map(str::to_owned)
            && let Some(entry) = self.accounts.get_mut(&member)
        {
            entry.dirty_prefs.clear();
        }
    }

    pub fn clear_group(&mut self) {
        self.identities.clear();
        self.accounts.clear();
        self.shares.clear();
        self.labels.clear();
    }

    pub fn has_active_shares(&self) -> bool {
        self.active_share_count() != 0
    }

    pub fn active_share_count(&self) -> usize {
        self.active_member()
            .and_then(|m| self.accounts.get(m))
            .map_or(0, |a| a.share_authorizations.len())
    }

    pub fn restorable_share_ids(&self, net: &Network) -> Vec<String> {
        let Some(account) = self.active_member().and_then(|m| self.accounts.get(m)) else {
            return Vec::new();
        };
        account.shares.iter().filter_map(|share| {
            let auth = account.share_authorizations.get(&share.id)?;
            auth.permits(share, net).then(|| share.id.clone())
        }).collect()
    }

    pub(crate) fn share_moved(&self, share: &Publication, before: &Network, net: &Network) -> bool {
        let Some(bound) = self.active_member().and_then(|m| self.accounts.get(m))
            .and_then(|account| account.share_authorizations.get(&share.id))
            .and_then(|auth| auth.lan) else { return false };
        // Compare with the actual grant even after an intermediate ARP miss.
        match net.share_lan(&share.rules.ips) {
            Some(current) => current != bound,
            // A Windows neighbor aging to Stale on an otherwise identical
            // path can keep a live grant, but cannot restore a new one.
            None => before.marker != net.marker || before.routes != net.routes,
        }
    }

    pub fn record_share_active(&mut self, id: &str, network: Option<&Network>) {
        let Some(member) = self.active_member().map(str::to_owned) else {
            return;
        };
        let entry = self.accounts.entry(member).or_default();
        if let Some(net) = network {
            let Some(share) = entry.shares.iter().find(|s| s.id == id) else { return };
            entry.share_authorizations.insert(id.to_owned(), ShareAuthorization::capture(share, net));
        } else {
            entry.share_authorizations.remove(id);
        }
    }

    pub fn clear_active_shares(&mut self) {
        if let Some(member) = self.active_member().map(str::to_owned)
            && let Some(entry) = self.accounts.get_mut(&member)
        {
            entry.share_authorizations.clear();
        }
    }

    pub fn save(&self, dir: &Path) -> Result<(), Code> {
        let bytes = serde_json::to_vec(self).map_err(|_| Code::Internal)?;
        save(&dir.join("device.json"), &bytes).map_err(|_| Code::Internal)
    }
}

const LOG_MAX: u64 = 10 * 1024 * 1024;
const LOG_AGE: u64 = 7 * 24 * 60 * 60;
const LOG_MSG_MAX: usize = 320;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub ts: u64,
    pub level: String,
    pub scope: String,
    pub message: String,
}

#[derive(Debug)]
pub struct Log {
    path: PathBuf,
    lock: Mutex<()>,
    verbose: AtomicBool,
    failure: Mutex<Option<ConnectFailure>>,
    opens: Mutex<OpenHistory>,
}

#[derive(Debug, Default)]
struct OpenHistory {
    generation: u64,
    opened: bool,
    failures: VecDeque<OpenFailure>,
}

#[derive(Debug)]
struct OpenFailure {
    generation: u64,
    direction: &'static str,
    peer: String,
    service: String,
    target: SocketAddrV4,
    failure: (&'static str, Code),
    last_write: Instant,
    suppressed: u32,
}

#[derive(Debug)]
struct ConnectFailure {
    stage: String,
    last_write: Instant,
    suppressed: u32,
}

fn sanitize_log_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(LOG_MSG_MAX));
    let mut prev_space = false;
    let mut count = 0usize;
    for ch in raw.trim().chars() {
        let mapped = if ch.is_control() { ' ' } else { ch };
        if mapped.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
                count += 1;
            }
        } else {
            out.push(mapped);
            prev_space = false;
            count += 1;
        }
        if count >= LOG_MSG_MAX {
            break;
        }
    }
    out.trim().to_owned()
}

fn code_level(code: Code) -> &'static str {
    match code {
        Code::Conflict
        | Code::DeviceRevoked
        | Code::Unauthorized
        | Code::ProtocolMismatch
        | Code::Internal => "ERR",
        _ => "WARN",
    }
}

impl Log {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("events.log"),
            lock: Mutex::new(()),
            verbose: AtomicBool::new(false),
            failure: Mutex::new(None),
            opens: Mutex::new(OpenHistory::default()),
        }
    }

    pub fn is_verbose(&self) -> bool {
        self.verbose.load(Ordering::Relaxed)
    }

    pub fn set_verbose(&self, enabled: bool) {
        self.verbose.store(enabled, Ordering::Relaxed);
    }

    pub fn record_info(&self, scope: &str, build: impl FnOnce() -> String) {
        if self.is_verbose() {
            self.record("INFO", scope, &build());
        }
    }

    // Log the first successful TCP open on a path, not every HTTP request.
    // A different service's success must not hide an outstanding failure.
    pub(crate) fn open_result(
        &self,
        generation: u64,
        direction: &'static str,
        peer: &str,
        request: &Open,
        elapsed: Duration,
        failure: Option<(&'static str, Code)>,
    ) {
        let mut history = self.opens.lock().unwrap();
        if generation < history.generation {
            return;
        }
        if generation != history.generation {
            history.generation = generation;
            history.opened = false;
        }
        let prior = history.failures.iter().position(|f| {
            f.target == request.target && f.peer == peer && f.service == request.service
        });
        if let Some(prev) = prior.map(|i| &mut history.failures[i])
            && let Some(reason) = failure
            && prev.generation == generation
            && prev.direction == direction
            && prev.failure == reason
            && prev.last_write.elapsed() < Duration::from_secs(60)
            && !self.is_verbose()
        {
            prev.suppressed = prev.suppressed.saturating_add(1);
            return;
        }
        let previous = prior.and_then(|i| history.failures.remove(i));
        let (level, outcome) = if let Some((stage, error)) = failure {
            if history.failures.len() >= 32 {
                history.failures.pop_front();
            }
            history.failures.push_back(OpenFailure {
                generation,
                direction,
                peer: peer.into(),
                service: request.service.clone(),
                target: request.target,
                failure: (stage, error),
                last_write: Instant::now(),
                suppressed: 0,
            });
            ("WARN", format!("stage={stage} res={error:?}"))
        } else {
            if history.opened && previous.is_none() {
                return;
            }
            history.opened = true;
            let event = if previous.is_some() { "restored" } else { "opened" };
            ("INFO", format!("stage=tcp res={event}"))
        };
        let mut message = format!(
            "dir={direction} peer={peer:.8} target={} ms={} {outcome}",
            request.target, elapsed.as_millis(),
        );
        if let Some(previous) = previous
            && previous.suppressed > 0
        {
            message.push_str(&format!(" previous_retries={}", previous.suppressed));
        }
        self.write_record(level, "flow", &message);
    }

    // Coalesce only consecutive retries of the same control handshake stage.
    // No timer or queue: a new cause, path or session ends the run.
    pub(crate) fn connect_failed(&self, stage: &str) {
        let mut failure = self.failure.lock().unwrap();
        let now = Instant::now();
        if let Some(prev) = failure.as_mut()
            && prev.stage == stage
            && now.duration_since(prev.last_write) < Duration::from_secs(60)
            && !self.is_verbose()
        {
            prev.suppressed = prev.suppressed.saturating_add(1);
            return;
        }
        let mut message = format!("connect failed stage={stage}");
        if let Some(prev) = failure.as_ref()
            && prev.suppressed != 0
        {
            message.push_str(&format!(" previous_retries={}", prev.suppressed));
        }
        *failure = Some(ConnectFailure { stage: stage.into(), last_write: now, suppressed: 0 });
        self.record("WARN", "ctl", &message);
    }

    // Low-frequency milestones stay visible without collecting verbose addresses or peer names.
    pub(crate) fn transition(&self, scope: &str, mut message: String) {
        if let Some(prev) = self.failure.lock().unwrap().take()
            && prev.suppressed != 0
        {
            message.push_str(&format!(" previous_retries={}", prev.suppressed));
        }
        self.write_record("INFO", scope, &message);
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    pub fn prune(&self) {
        use io::{BufRead, BufReader};
        let _lock = self.lock.lock().unwrap();
        let Ok(file) = private_file().read(true).open(&self.path).and_then(vetted) else {
            return;
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let cutoff = Self::now().saturating_sub(LOG_AGE - 60);
        let valid = |line: &str| {
            line.split_once(' ')
                .and_then(|(t, _)| t.parse::<u64>().ok())
                .is_some_and(|t| t > cutoff && t <= Self::now())
        };
        if reader
            .read_line(&mut line)
            .ok()
            .filter(|n| *n > 0)
            .is_some()
            && !valid(&line)
        {
            let recent = reader
                .lines()
                .map_while(Result::ok)
                .filter(|l| valid(l))
                .map(|l| format!("{l}\n"))
                .collect::<String>();
            let _ = save(&self.path, recent.as_bytes());
        }
    }

    fn append_line(&self, line: &str) {
        let _lock = self.lock.lock().unwrap();
        let rotate = fs::metadata(&self.path).is_ok_and(|m| m.len() + line.len() as u64 > LOG_MAX);
        let mut options = private_file();
        options.create(true);
        if rotate {
            options.write(true);
        } else {
            options.append(true);
        }
        if let Ok(mut f) = options.open(&self.path).and_then(vetted)
            && (!rotate || f.set_len(0).is_ok())
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    pub fn event(&self, code: Code) {
        let level = code_level(code);
        let line = format!("{} {level} core {code:?} ({code})\n", Self::now());
        self.append_line(&line);
    }

    pub fn record(&self, level: &str, scope: &str, message: &str) {
        let lvl = match level {
            "ERR" | "WARN" | "INFO" => level,
            _ => "INFO",
        };
        if lvl == "INFO" && !self.is_verbose() {
            return;
        }
        self.write_record(lvl, scope, message);
    }

    fn write_record(&self, lvl: &str, scope: &str, message: &str) {
        let clean = sanitize_log_text(message);
        if clean.is_empty() {
            return;
        }
        let sc = scope
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(16)
            .collect::<String>();
        let sc = if sc.is_empty() { "core" } else { sc.as_str() };
        let line = format!("{} {lvl} {sc} {clean}\n", Self::now());
        self.append_line(&line);
    }

    pub fn tail(&self, limit: usize) -> Vec<LogEntry> {
        use io::{BufRead, BufReader, Seek, SeekFrom};
        let cap = limit.clamp(1, 500);
        let _lock = self.lock.lock().unwrap();
        let Ok(mut file) = private_file().read(true).open(&self.path).and_then(vetted) else {
            return Vec::new();
        };
        let window = (cap as u64).saturating_mul(1024).clamp(32 * 1024, 512 * 1024);
        let mut skipped_partial = false;
        if let Ok(meta) = file.metadata()
            && meta.len() > window
            && file.seek(SeekFrom::Start(meta.len() - window)).is_ok()
        {
            skipped_partial = true;
        }
        let mut reader = BufReader::new(file);
        let mut raw_line = Vec::new();
        if skipped_partial {
            // Discard the first partial line when seeking into the middle of a large log file.
            let _ = reader.read_until(b'\n', &mut raw_line);
        }
        let mut ring = std::collections::VecDeque::with_capacity(cap);
        loop {
            raw_line.clear();
            match reader.read_until(b'\n', &mut raw_line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            let line = String::from_utf8_lossy(&raw_line);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((ts_str, rest)) = trimmed.split_once(' ') else {
                continue;
            };
            let Ok(ts) = ts_str.parse::<u64>() else {
                continue;
            };
            let entry = if let Some((lvl, after_lvl)) = rest.split_once(' ')
                && matches!(lvl, "ERR" | "WARN" | "INFO")
                && let Some((scope, msg)) = after_lvl.split_once(' ')
            {
                LogEntry {
                    ts,
                    level: lvl.to_owned(),
                    scope: scope.to_owned(),
                    message: msg.to_owned(),
                }
            } else {
                LogEntry {
                    ts,
                    level: "WARN".to_owned(),
                    scope: "core".to_owned(),
                    message: rest.to_owned(),
                }
            };
            if ring.len() == cap {
                ring.pop_front();
            }
            ring.push_back(entry);
        }
        ring.into_iter().collect()
    }

    pub fn clear(&self) -> io::Result<()> {
        self.failure.lock().unwrap().take();
        *self.opens.lock().unwrap() = OpenHistory::default();
        let _lock = self.lock.lock().unwrap();
        if self.path.exists() {
            save(&self.path, b"")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn wired() -> Network {
        let addresses = (20..25).map(|n| Ipv4Addr::new(192, 0, 2, n)).collect::<Vec<_>>();
        Network {
            marker: r#"["en0:192.0.2.1"]/["en0:192.0.2.1:020000000001"]"#.into(),
            lans: vec![crate::platform::Lan {
                index: 2,
                gateway: Ipv4Addr::new(192, 0, 2, 1),
                mac: Some("020000000001".into()),
                addresses: addresses.clone(),
            }],
            routes: vec![crate::platform::Underlay {
                cidr: "192.0.2.0/24".parse().unwrap(),
                index: 2,
                metric: 10,
            }],
            addresses,
            ..Network::default()
        }
    }

    fn publication(ips: &str) -> Publication {
        serde_json::from_value(serde_json::json!({
            "id": "svc", "name": "service", "rules": fesen_acl::Rules::parse(ips, "8080").unwrap()
        })).unwrap()
    }

    #[test]
    fn wired_to_wifi_preserves_lan_but_not_a_reassigned_local_address() {
        let mut net = wired();
        let mut share = publication("192.0.2.20");
        let local = ShareAuthorization::capture(&share, &net);
        let remote = publication("192.0.2.35");
        let peer = ShareAuthorization::capture(&remote, &net);
        net.marker = net.marker.replace("en0", "en1");
        net.lans[0].index = 9;
        net.routes[0].index = 9;
        assert!(local.permits(&share, &net) && peer.permits(&remote, &net));
        net.addresses = vec![Ipv4Addr::new(192, 0, 2, 35)];
        net.lans[0].addresses.clone_from(&net.addresses);
        assert!(!local.permits(&share, &net) && !peer.permits(&remote, &net));
        share.follow_local = true;
        assert!(local.permits(&share, &net));
        net.lans[0].mac = Some("020000000003".into());
        assert!(!local.permits(&share, &net));
    }

    #[test]
    fn exact_legacy_marker_needs_fresh_hardware_evidence() {
        let mut net = wired();
        let share = publication("192.0.2.35");
        let legacy: ShareAuthorization = serde_json::from_value(serde_json::json!({
            "network": net.marker, "local_target": false,
        })).unwrap();
        assert!(legacy.permits(&share, &net));
        net.lans[0].mac = None;
        assert!(!legacy.permits(&share, &net));
        let missing = ShareAuthorization::capture(&share, &net);
        net.lans[0].mac = Some("020000000001".into());
        assert!(!missing.permits(&share, &net));
        let weak = ShareAuthorization { network: r#"["en0:192.0.2.1"]/[]"#.into(), ..legacy };
        assert!(!weak.permits(&share, &net));
    }

    #[test]
    fn ranges_refuse_ambiguous_routes_and_default_fallback() {
        let mut net = wired();
        let share = publication("192.0.2.30-192.0.2.90");
        let auth = ShareAuthorization::capture(&share, &net);
        assert!(auth.permits(&share, &net));
        net.routes.push(crate::platform::Underlay {
            cidr: "192.0.2.64/28".parse().unwrap(),
            index: 7,
            metric: 20,
        });
        assert!(!auth.permits(&share, &net));
        net.routes[1].cidr = net.routes[0].cidr;
        assert!(auth.permits(&share, &net));
        net.routes[1].metric = 10;
        assert!(!auth.permits(&share, &net));
        net.routes.pop();
        net.routes[0].cidr = fesen_acl::Cidr::new(Ipv4Addr::UNSPECIFIED, 0).unwrap();
        assert!(!auth.permits(&share, &net));
    }

    #[test]
    fn legacy_shares_require_confirmation_and_never_infer_a_local_target() {
        let rule = fesen_acl::Rules::parse("192.0.2.20", "8080").unwrap();
        let mut local: Local = serde_json::from_value(serde_json::json!({
            "session": { "member": "alice", "token": "test" },
            "accounts": { "alice": {
                "shares": [{ "id": "svc", "name": "service", "rules": rule }],
                "active_shares": ["svc"], "share_network": "office"
            }}
        })).unwrap();
        let mut net = Network {
            marker: "office".into(),
            addresses: vec![Ipv4Addr::new(192, 0, 2, 20)],
            ..Network::default()
        };
        assert!(!local.shares()[0].follow_local);
        assert!(!local.has_active_shares());
        assert!(local.restorable_share_ids(&net).is_empty());
        local.record_share_active("svc", Some(&net));
        assert_eq!(local.restorable_share_ids(&net), ["svc"]);
        net.addresses = vec![Ipv4Addr::new(192, 0, 2, 21)];
        assert!(local.restorable_share_ids(&net).is_empty());
        net.marker = "office/[]".into();
        local.record_share_active("svc", Some(&net));
        assert!(local.restorable_share_ids(&net).is_empty());
    }

    #[test]
    fn log_coalesces_retries_until_cause_or_session_changes() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(dir.path());
        for _ in 0..4 {
            log.connect_failed("dns_empty");
        }
        log.connect_failed("tcp");
        log.connect_failed("tcp");
        log.transition("net", "changed".into());
        log.connect_failed("tcp");
        log.failure.lock().unwrap().as_mut().unwrap().last_write -= Duration::from_secs(60);
        log.connect_failed("tcp");
        log.transition("ctl", "connected".into());
        let entries = log.tail(10);
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[0].message, "connect failed stage=dns_empty");
        assert_eq!(entries[1].message, "connect failed stage=tcp previous_retries=3");
        assert_eq!(entries[2].message, "changed previous_retries=1");
        assert_eq!(entries[5].level, "INFO");
        log.set_verbose(true);
        log.connect_failed("tcp");
        log.connect_failed("tcp");
        assert_eq!(log.tail(10).len(), 8);
        log.clear().unwrap();
        log.set_verbose(false);
        log.connect_failed("tcp");
        assert_eq!(log.tail(10).len(), 1);
    }

    #[test]
    fn flow_milestones_only_coalesce_matching_failures_and_recover_the_right_target() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(dir.path());
        let report = |generation, port, failure| {
            let request = Open {
                service: "svc".into(),
                target: SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 8), port),
            };
            log.open_result(generation, "out_tun", "reader", &request, Duration::from_millis(45), failure);
        };
        let failed = Some(("handshake", Code::DirectFailed));
        for _ in 0..4 {
            report(1, 80, failed);
        }
        report(1, 443, None);
        report(1, 443, None);
        report(1, 80, Some(("candidates", Code::DirectFailed)));
        report(1, 80, failed);
        log.opens.lock().unwrap().failures[0].last_write -= Duration::from_secs(60);
        report(1, 80, failed);
        report(1, 80, failed);
        report(2, 80, None);
        report(1, 80, failed); // A cancelled attempt from the old path.
        report(2, 80, None);
        let entries = log.tail(20);
        assert_eq!(entries.len(), 6);
        assert!(entries[0].message.contains("target=192.0.2.8:80 ms=45 stage=handshake res=DirectFailed"));
        assert!(entries[1].message.contains("stage=tcp res=opened"));
        assert!(entries[2].message.contains("stage=candidates res=DirectFailed previous_retries=3"));
        assert!(entries[5].message.contains("res=restored previous_retries=1"));
        report(3, 80, failed);
        log.clear().unwrap();
        report(3, 80, failed);
        assert_eq!(log.tail(10).len(), 1);
    }

    #[test]
    fn events_drop_expired_entries_and_stay_within_quota() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(dir.path());
        let now = Log::now();
        let fresh = format!("{now} Offline\n");
        let expired = now.saturating_sub(LOG_AGE + 1);
        save(
            &log.path,
            format!("{expired} Unauthorized\n{fresh}").as_bytes(),
        )
        .unwrap();
        log.prune();
        assert_eq!(fs::read_to_string(&log.path).unwrap(), fresh);

        private_file()
            .write(true)
            .open(&log.path)
            .unwrap()
            .set_len(LOG_MAX - 1)
            .unwrap();
        log.event(Code::TargetTimeout);
        let contents = fs::read_to_string(&log.path).unwrap();
        assert_eq!(contents.lines().count(), 1);
        assert!(contents.contains("TargetTimeout"));
        assert!(contents.len() < LOG_MAX as usize);

        log.record("INFO", "tun", "suppressed while non-verbose");
        assert_eq!(log.tail(10).len(), 1);

        log.set_verbose(true);
        log.record("INFO", "tun", "ready addr=198.18.0.0\nline2");
        let entries = log.tail(10);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].level, "INFO");
        assert_eq!(entries[1].scope, "tun");
        assert_eq!(entries[1].message, "ready addr=198.18.0.0 line2");

        log.clear().unwrap();
        assert!(log.tail(10).is_empty());

        // Large file tail seeks near EOF and returns exact latest entries without scanning from 0.
        let mut big = String::new();
        for i in 0..1200u64 {
            big.push_str(&format!(
                "{} WARN flow entry-{i} 中文填充内容用于验证多字节字符切分边界测试\n",
                now + i
            ));
        }
        assert!(big.len() > 64 * 1024);
        save(&log.path, big.as_bytes()).unwrap();
        let tail = log.tail(5);
        assert_eq!(tail.len(), 5);
        assert!(tail[0].message.starts_with("entry-1195 "));
        assert!(tail[4].message.starts_with("entry-1199 "));
    }
}
