mod install;
mod resolve;
#[cfg(test)]
mod tests;

use crate::kit::update_verify::{self, VerifySpec};
use futures_util::StreamExt;
use reqwest::{Client, Url};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter, Manager};
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex, watch},
};

use install::platform_install;
#[cfg(target_os = "macos")]
pub(crate) use install::{codesign_team_identifier, update_handoff};
use resolve::{
    PlatformKind, build_http_client, current_platform, is_allowed_url, platform_signed,
    resolve_candidate, safe_release_page,
};

pub(super) const REPO: &str = "Hxgh/fesen";
pub(super) const PRIMARY_MANIFEST_URL: &str =
    "https://github.com/Hxgh/fesen/releases/latest/download/latest.json";
pub(super) const FALLBACK_API_URL: &str = "https://api.github.com/repos/Hxgh/fesen/releases/latest";
pub(super) const FALLBACK_WEB_URL: &str = "https://github.com/Hxgh/fesen/releases/latest";
pub(super) const FALLBACK_DOWNLOAD_BASE: &str = "https://github.com/Hxgh/fesen/releases/download";
pub(super) const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_CHECKSUMS_BYTES: usize = 256 * 1024;
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate {
        current: String,
        checked_at: u64,
    },
    Available {
        current: String,
        version: String,
        notes: String,
        pub_date: Option<String>,
        size: Option<u64>,
        release_url: Option<String>,
    },
    Downloading {
        current: String,
        version: String,
        notes: String,
        pub_date: Option<String>,
        speed_bps: u64,
        downloaded: u64,
        total: Option<u64>,
        release_url: Option<String>,
    },
    Paused {
        current: String,
        version: String,
        notes: String,
        pub_date: Option<String>,
        downloaded: u64,
        total: Option<u64>,
        release_url: Option<String>,
    },
    Ready {
        current: String,
        version: String,
        notes: String,
        pub_date: Option<String>,
        size: u64,
        release_url: Option<String>,
    },
    Installing {
        current: String,
        version: String,
        notes: String,
        pub_date: Option<String>,
        release_url: Option<String>,
    },
    RestartRequired {
        version: String,
    },
    Error {
        current: String,
        stage: String,
        message: String,
        version: Option<String>,
        notes: Option<String>,
        pub_date: Option<String>,
        size: Option<u64>,
        release_url: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub version: String,
    pub notes: String,
    pub pub_date: Option<String>,
    pub release_url: Option<String>,
    pub asset_name: String,
    pub download_url: String,
    pub sha256: String,
    pub signature: Option<String>,
    pub size: Option<u64>,
}

#[derive(Clone, Debug)]
struct CachedArtifact {
    candidate: Candidate,
    path: PathBuf,
    size: u64,
}

#[derive(Clone, Debug)]
pub struct EndpointConfig {
    pub manifest_url: String,
    pub api_url: String,
    pub web_latest_url: String,
    pub download_base_url: String,
    pub test_origin: Option<(String, String, Option<u16>)>,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        #[cfg(debug_assertions)]
        if let Ok(custom) = std::env::var("FESEN_UPDATE_ENDPOINT") {
            let trimmed = custom.trim();
            if let Ok(parsed) = Url::parse(trimmed)
                && parsed.scheme() == "http"
                && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
            {
                let test_origin = Some((
                    parsed.scheme().to_owned(),
                    parsed.host_str().unwrap_or_default().to_owned(),
                    parsed.port_or_known_default(),
                ));
                let manifest_url = parsed.to_string();
                let api_url = parsed
                    .join("release.json")
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| manifest_url.clone());
                let web_latest_url = parsed
                    .join("releases/latest")
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| manifest_url.clone());
                let download_base_url = parsed
                    .join("releases/download")
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| manifest_url.clone());
                return Self {
                    manifest_url,
                    api_url,
                    web_latest_url,
                    download_base_url,
                    test_origin,
                };
            }
        }
        Self {
            manifest_url: PRIMARY_MANIFEST_URL.to_owned(),
            api_url: FALLBACK_API_URL.to_owned(),
            web_latest_url: FALLBACK_WEB_URL.to_owned(),
            download_base_url: FALLBACK_DOWNLOAD_BASE.to_owned(),
            test_origin: None,
        }
    }
}

pub struct ManagerState {
    inner: Mutex<Inner>,
    op_lock: Mutex<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopMode {
    Pause,
    Cancel,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct PartMeta {
    version: String,
    sha256: String,
    etag: Option<String>,
    total: Option<u64>,
}

fn part_meta_path(part_path: &Path) -> PathBuf {
    let mut name = part_path.file_name().unwrap_or_default().to_os_string();
    name.push(".json");
    part_path.with_file_name(name)
}

async fn read_part_meta(part_path: &Path) -> Option<PartMeta> {
    let raw = tokio::fs::read(part_meta_path(part_path)).await.ok()?;
    serde_json::from_slice(&raw).ok()
}

async fn write_part_meta(part_path: &Path, meta: &PartMeta) -> Result<(), String> {
    let path = part_meta_path(part_path);
    let bytes = serde_json::to_vec(meta).map_err(|_| "internal".to_owned())?;
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, &bytes)
        .await
        .map_err(|_| "update_failed".to_owned())?;
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|_| "update_failed".to_owned())
}

async fn remove_part_files(part_path: &Path) {
    let _ = tokio::fs::remove_file(part_path).await;
    let _ = tokio::fs::remove_file(part_meta_path(part_path)).await;
}

fn part_matches_candidate(meta: Option<&PartMeta>, candidate_sha256: &str) -> bool {
    meta.is_some_and(|m| m.sha256 == candidate_sha256)
}

fn is_protected_state(state: &UpdateState) -> bool {
    matches!(
        state,
        UpdateState::Downloading { .. }
            | UpdateState::Paused { .. }
            | UpdateState::Ready { .. }
            | UpdateState::Installing { .. }
            | UpdateState::RestartRequired { .. }
    )
}

fn should_skip_check_commit(current_rev: u64, expected_rev: u64, state: &UpdateState) -> bool {
    current_rev != expected_rev || is_protected_state(state)
}

fn set_state(guard: &mut Inner, next: UpdateState) {
    guard.state_rev = guard.state_rev.wrapping_add(1);
    guard.state = next;
}

struct Inner {
    state: UpdateState,
    state_rev: u64,
    candidate: Option<Candidate>,
    cached: Option<CachedArtifact>,
    cancel_tx: Option<watch::Sender<bool>>,
    stop_mode: Option<StopMode>,
    download_gen: u64,
}

impl Default for ManagerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ManagerState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: UpdateState::Idle,
                state_rev: 0,
                candidate: None,
                cached: None,
                cancel_tx: None,
                stop_mode: None,
                download_gen: 0,
            }),
            op_lock: Mutex::new(()),
        }
    }

    pub async fn snapshot(&self) -> UpdateState {
        self.inner.lock().await.state.clone()
    }

    pub async fn pause_download(&self) -> UpdateState {
        let mut guard = self.inner.lock().await;
        if matches!(guard.state, UpdateState::Downloading { .. }) {
            guard.stop_mode = Some(StopMode::Pause);
            if let Some(tx) = guard.cancel_tx.take() {
                let _ = tx.send(true);
            }
            if let UpdateState::Downloading {
                current,
                version,
                notes,
                pub_date,
                downloaded,
                total,
                release_url,
                ..
            } = guard.state.clone()
            {
                set_state(
                    &mut guard,
                    UpdateState::Paused {
                        current,
                        version,
                        notes,
                        pub_date,
                        downloaded,
                        total,
                        release_url,
                    },
                );
            }
        }
        guard.state.clone()
    }

    pub async fn cancel_download(&self, cache_dir: Option<&Path>) -> UpdateState {
        let (candidate, was_downloading) = {
            let mut guard = self.inner.lock().await;
            let was_downloading = matches!(guard.state, UpdateState::Downloading { .. });
            guard.stop_mode = Some(StopMode::Cancel);
            if let Some(tx) = guard.cancel_tx.take() {
                let _ = tx.send(true);
            }
            let c = guard.candidate.clone();
            if matches!(
                guard.state,
                UpdateState::Downloading { .. } | UpdateState::Paused { .. }
            ) && let Some(ref cand) = c
            {
                set_state(&mut guard, available_state(cand));
            }
            (c, was_downloading)
        };
        if !was_downloading && let (Some(dir), Some(cand)) = (cache_dir, candidate) {
            let _op = self.op_lock.lock().await;
            let guard = self.inner.lock().await;
            if !matches!(guard.state, UpdateState::Downloading { .. }) {
                drop(guard);
                let part = dir.join(format!("{}.part", cand.asset_name));
                remove_part_files(&part).await;
            }
        }
        self.inner.lock().await.state.clone()
    }
}

pub(super) fn current_version_str() -> &'static str {
    option_env!("FESEN_APP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn current_version() -> Result<Version, String> {
    Version::parse(current_version_str().trim_start_matches(['v', 'V']))
        .map_err(|_| "internal".to_owned())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn available_state(c: &Candidate) -> UpdateState {
    UpdateState::Available {
        current: current_version_str().to_owned(),
        version: c.version.clone(),
        notes: c.notes.clone(),
        pub_date: c.pub_date.clone(),
        size: c.size,
        release_url: c.release_url.clone(),
    }
}

fn ready_state(c: &Candidate, size: u64) -> UpdateState {
    UpdateState::Ready {
        current: current_version_str().to_owned(),
        version: c.version.clone(),
        notes: c.notes.clone(),
        pub_date: c.pub_date.clone(),
        size,
        release_url: c.release_url.clone(),
    }
}

fn update_key(kind: PlatformKind) -> Option<&'static minisign_verify::PublicKey> {
    if matches!(kind, PlatformKind::AndroidArm64) {
        return None;
    }
    static KEY: std::sync::LazyLock<minisign_verify::PublicKey> = std::sync::LazyLock::new(|| {
        update_verify::decode_minisign_pubkey(include_str!("../../update.key.pub"))
            .expect("valid embedded update public key")
    });
    Some(&KEY)
}

async fn verify_package(path: &Path, candidate: &Candidate) -> Result<u64, String> {
    let path = path.to_owned();
    let c = candidate.clone();
    tokio::task::spawn_blocking(move || {
        update_verify::verify_file_sync(
            &path,
            VerifySpec {
                expected_sha256: &c.sha256,
                expected_size: c.size,
                pubkey: update_key(current_platform()),
                signature: c.signature.as_deref(),
                expected_version: &c.version,
                expected_asset_name: &c.asset_name,
            },
        )
        .map_err(|_| "update_verify_failed".to_owned())
    })
    .await
    .map_err(|_| "update_failed".to_owned())?
}

pub(super) fn updates_dir<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_cache_dir()
        .map_err(|_| "internal".to_owned())?
        .join("updates");
    Ok(dir)
}

fn emit_state<R: tauri::Runtime>(app: &AppHandle<R>, state: &UpdateState) {
    let _ = app.emit_to("main", "kit-update-state", state);
}

pub async fn cleanup_stale_updates<R: tauri::Runtime>(app: AppHandle<R>) {
    let Ok(dir) = updates_dir(&app) else { return };
    let Ok(current) = current_version() else {
        return;
    };
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.ends_with(".part")
            || name.ends_with(".part.json")
            || name.ends_with(".part.json.tmp")
            || name.starts_with(".stage-")
        {
            if path.is_dir() {
                let _ = tokio::fs::remove_dir_all(&path).await;
            } else {
                let _ = tokio::fs::remove_file(&path).await;
            }
            continue;
        }
        if let Some(ver_str) = extract_version_from_filename(name)
            && let Ok(ver) = Version::parse(ver_str)
            && ver <= current
        {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

fn extract_version_from_filename(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("fesen_")?;
    let (ver, _) = rest.split_once('_')?;
    Some(ver)
}

pub async fn check_update<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
    silent: bool,
) -> UpdateState {
    check_with_endpoints(app, mgr, &EndpointConfig::default(), silent).await
}

async fn check_with_endpoints<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
    endpoints: &EndpointConfig,
    silent: bool,
) -> UpdateState {
    let expected_rev = {
        let mut guard = mgr.inner.lock().await;
        match &guard.state {
            UpdateState::Checking
            | UpdateState::Downloading { .. }
            | UpdateState::Paused { .. }
            | UpdateState::Installing { .. }
            | UpdateState::RestartRequired { .. }
            | UpdateState::Ready { .. } => return guard.state.clone(),
            _ => {}
        }
        if !silent {
            set_state(&mut guard, UpdateState::Checking);
            emit_state(app, &guard.state);
        }
        guard.state_rev
    };

    let _op = mgr.op_lock.lock().await;
    {
        let guard = mgr.inner.lock().await;
        if should_skip_check_commit(guard.state_rev, expected_rev, &guard.state) {
            return guard.state.clone();
        }
    }

    let kind = current_platform();
    let mac_signed = platform_signed();
    let current = match current_version() {
        Ok(v) => v,
        Err(msg) => {
            return set_check_error(app, mgr, expected_rev, silent, msg).await;
        }
    };
    if matches!(kind, PlatformKind::Unsupported) {
        let state = UpdateState::UpToDate {
            current: current_version_str().to_owned(),
            checked_at: now_unix_secs(),
        };
        let mut guard = mgr.inner.lock().await;
        if should_skip_check_commit(guard.state_rev, expected_rev, &guard.state) {
            return guard.state.clone();
        }
        set_state(&mut guard, state.clone());
        emit_state(app, &state);
        return state;
    }

    let client = match build_http_client(endpoints) {
        Ok(c) => c,
        Err(msg) => return set_check_error(app, mgr, expected_rev, silent, msg).await,
    };

    let candidate = match resolve_candidate(&client, endpoints, &current, kind, mac_signed).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            let state = UpdateState::UpToDate {
                current: current_version_str().to_owned(),
                checked_at: now_unix_secs(),
            };
            let mut guard = mgr.inner.lock().await;
            if should_skip_check_commit(guard.state_rev, expected_rev, &guard.state) {
                return guard.state.clone();
            }
            guard.candidate = None;
            guard.cached = None;
            set_state(&mut guard, state.clone());
            if !silent {
                emit_state(app, &state);
            }
            return state;
        }
        Err(msg) => return set_check_error(app, mgr, expected_rev, silent, msg).await,
    };

    if let Ok(dir) = updates_dir(app) {
        let cached_path = dir.join(&candidate.asset_name);
        if let Ok(actual_size) = verify_package(&cached_path, &candidate).await {
            let ready = ready_state(&candidate, actual_size);
            let mut guard = mgr.inner.lock().await;
            if should_skip_check_commit(guard.state_rev, expected_rev, &guard.state) {
                return guard.state.clone();
            }
            guard.candidate = Some(candidate.clone());
            guard.cached = Some(CachedArtifact {
                candidate,
                path: cached_path,
                size: actual_size,
            });
            set_state(&mut guard, ready.clone());
            emit_state(app, &ready);
            return ready;
        }
    }

    let avail = available_state(&candidate);
    let mut guard = mgr.inner.lock().await;
    if should_skip_check_commit(guard.state_rev, expected_rev, &guard.state) {
        return guard.state.clone();
    }
    guard.candidate = Some(candidate);
    guard.cached = None;
    set_state(&mut guard, avail.clone());
    emit_state(app, &avail);
    avail
}

async fn set_check_error<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
    expected_rev: u64,
    silent: bool,
    message: String,
) -> UpdateState {
    let mut guard = mgr.inner.lock().await;
    if should_skip_check_commit(guard.state_rev, expected_rev, &guard.state) {
        return guard.state.clone();
    }
    if silent {
        if matches!(guard.state, UpdateState::Checking) {
            set_state(&mut guard, UpdateState::Idle);
        }
        return guard.state.clone();
    }
    let state = UpdateState::Error {
        current: current_version_str().to_owned(),
        stage: "check".to_owned(),
        message,
        version: None,
        notes: None,
        pub_date: None,
        size: None,
        release_url: None,
    };
    set_state(&mut guard, state.clone());
    emit_state(app, &state);
    state
}

pub async fn pause_update<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
) -> UpdateState {
    let next = mgr.pause_download().await;
    emit_state(app, &next);
    next
}

pub async fn cancel_update<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
) -> UpdateState {
    let dir = updates_dir(app).ok();
    let next = mgr.cancel_download(dir.as_deref()).await;
    emit_state(app, &next);
    next
}

pub async fn download_update<R: tauri::Runtime>(
    app: AppHandle<R>,
    mgr: Arc<ManagerState>,
) -> Result<UpdateState, String> {
    download_with_endpoints(app, mgr, EndpointConfig::default()).await
}

async fn ensure_download_dir(dir: &Path) -> Result<(), String> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|_| "update_failed".to_owned())
}

async fn download_with_endpoints<R: tauri::Runtime>(
    app: AppHandle<R>,
    mgr: Arc<ManagerState>,
    endpoints: EndpointConfig,
) -> Result<UpdateState, String> {
    {
        let guard = mgr.inner.lock().await;
        if matches!(
            guard.state,
            UpdateState::Downloading { .. }
                | UpdateState::Ready { .. }
                | UpdateState::Installing { .. }
                | UpdateState::RestartRequired { .. }
        ) {
            return Ok(guard.state.clone());
        }
    }
    let _op = mgr.op_lock.lock().await;
    let pre_candidate = {
        let guard = mgr.inner.lock().await;
        if matches!(
            guard.state,
            UpdateState::Downloading { .. }
                | UpdateState::Ready { .. }
                | UpdateState::Installing { .. }
                | UpdateState::RestartRequired { .. }
        ) {
            return Ok(guard.state.clone());
        }
        let Some(c) = guard.candidate.clone() else {
            return Err("update_not_ready".to_owned());
        };
        c
    };

    let dir = updates_dir(&app).map_err(|_| "internal".to_owned())?;
    ensure_download_dir(&dir).await?;

    let part_path = dir.join(format!("{}.part", pre_candidate.asset_name));
    let part_meta = read_part_meta(&part_path).await;
    let valid_part_len = if part_matches_candidate(part_meta.as_ref(), &pre_candidate.sha256) {
        tokio::fs::metadata(&part_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0)
    } else {
        0
    };

    let (candidate, rx, my_gen) = {
        let mut guard = mgr.inner.lock().await;
        match &guard.state {
            UpdateState::Downloading { .. }
            | UpdateState::Ready { .. }
            | UpdateState::Installing { .. }
            | UpdateState::RestartRequired { .. } => {
                return Ok(guard.state.clone());
            }
            _ => {}
        }
        let Some(c) = guard.candidate.clone() else {
            return Err("update_not_ready".to_owned());
        };
        let initial_downloaded = match &guard.state {
            UpdateState::Paused { downloaded, .. } => *downloaded,
            _ => valid_part_len,
        };
        guard.download_gen = guard.download_gen.wrapping_add(1);
        let my_gen = guard.download_gen;
        let (tx, rx) = watch::channel(false);
        guard.cancel_tx = Some(tx);
        guard.stop_mode = None;
        set_state(
            &mut guard,
            UpdateState::Downloading {
                current: current_version_str().to_owned(),
                version: c.version.clone(),
                notes: c.notes.clone(),
                pub_date: c.pub_date.clone(),
                speed_bps: 0,
                downloaded: initial_downloaded,
                total: c.size,
                release_url: c.release_url.clone(),
            },
        );
        emit_state(&app, &guard.state);
        (c, rx, my_gen)
    };

    let final_path = dir.join(&candidate.asset_name);
    if let Ok(size) = verify_package(&final_path, &candidate).await {
        remove_part_files(&part_path).await;
        let ready = ready_state(&candidate, size);
        let mut guard = mgr.inner.lock().await;
        guard.cancel_tx = None;
        guard.stop_mode = None;
        guard.cached = Some(CachedArtifact {
            candidate,
            path: final_path,
            size,
        });
        set_state(&mut guard, ready.clone());
        emit_state(&app, &ready);
        return Ok(ready);
    }

    let dl_url = match Url::parse(&candidate.download_url) {
        Ok(u) if is_allowed_url(&u, &endpoints) => u,
        _ => return fail_download(&app, &mgr, &candidate, "update_verify_failed".to_owned()).await,
    };

    let client = match build_http_client(&endpoints) {
        Ok(c) => c,
        Err(e) => return fail_download(&app, &mgr, &candidate, e).await,
    };

    let result = stream_verified_download(
        &app,
        &mgr,
        &client,
        dl_url,
        &part_path,
        &final_path,
        &candidate,
        rx,
    )
    .await;

    match result {
        Ok(size) => {
            let ready = ready_state(&candidate, size);
            let mut guard = mgr.inner.lock().await;
            if guard.download_gen != my_gen {
                return Ok(guard.state.clone());
            }
            guard.cancel_tx = None;
            guard.stop_mode = None;
            guard.cached = Some(CachedArtifact {
                candidate,
                path: final_path,
                size,
            });
            set_state(&mut guard, ready.clone());
            emit_state(&app, &ready);
            Ok(ready)
        }
        Err(code) if code == "cancelled" => {
            let mut guard = mgr.inner.lock().await;
            if guard.download_gen != my_gen {
                return Ok(guard.state.clone());
            }
            let mode = guard.stop_mode.take().unwrap_or(StopMode::Cancel);
            guard.cancel_tx = None;
            match mode {
                StopMode::Pause => {
                    let dl = tokio::fs::metadata(&part_path)
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0);
                    let paused = UpdateState::Paused {
                        current: current_version_str().to_owned(),
                        version: candidate.version.clone(),
                        notes: candidate.notes.clone(),
                        pub_date: candidate.pub_date.clone(),
                        downloaded: dl,
                        total: candidate.size,
                        release_url: candidate.release_url.clone(),
                    };
                    set_state(&mut guard, paused.clone());
                    emit_state(&app, &paused);
                    Ok(paused)
                }
                StopMode::Cancel => {
                    drop(guard);
                    remove_part_files(&part_path).await;
                    let avail = available_state(&candidate);
                    let mut guard = mgr.inner.lock().await;
                    if guard.download_gen != my_gen {
                        return Ok(guard.state.clone());
                    }
                    set_state(&mut guard, avail.clone());
                    emit_state(&app, &avail);
                    Ok(avail)
                }
            }
        }
        Err(code) => {
            remove_part_files(&part_path).await;
            fail_download(&app, &mgr, &candidate, code).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_verified_download<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
    client: &Client,
    url: Url,
    part_path: &Path,
    final_path: &Path,
    candidate: &Candidate,
    mut cancel: watch::Receiver<bool>,
) -> Result<u64, String> {
    let meta = read_part_meta(part_path).await;
    let mut existing = tokio::fs::metadata(part_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if existing > 0 && !part_matches_candidate(meta.as_ref(), &candidate.sha256) {
        remove_part_files(part_path).await;
        existing = 0;
    }
    if existing >= MAX_PACKAGE_BYTES || candidate.size.is_some_and(|s| existing > s) {
        remove_part_files(part_path).await;
        existing = 0;
    }

    let mut req = client.get(url.clone());
    if existing > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        if let Some(etag) = meta.as_ref().and_then(|m| m.etag.as_deref()) {
            req = req.header(reqwest::header::IF_RANGE, etag);
        }
    }
    let mut resp = tokio::select! {
        _ = cancel.changed() => return Err("cancelled".to_owned()),
        res = tokio::time::timeout(Duration::from_secs(20), req.send()) => {
            res.map_err(|_| "update_network".to_owned())?
               .map_err(|_| "update_network".to_owned())?
        }
    };
    if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        if let Ok(size) = verify_package(part_path, candidate).await {
            if tokio::fs::try_exists(final_path).await.unwrap_or(false) {
                let _ = tokio::fs::remove_file(final_path).await;
            }
            tokio::fs::rename(part_path, final_path)
                .await
                .map_err(|_| "update_failed".to_owned())?;
            let _ = tokio::fs::remove_file(part_meta_path(part_path)).await;
            return Ok(size);
        }
        remove_part_files(part_path).await;
        existing = 0;
        resp = tokio::select! {
            _ = cancel.changed() => return Err("cancelled".to_owned()),
            res = tokio::time::timeout(Duration::from_secs(20), client.get(url).send()) => {
                res.map_err(|_| "update_network".to_owned())?
                   .map_err(|_| "update_network".to_owned())?
            }
        };
    }

    if !resp.status().is_success() {
        return Err("update_network".to_owned());
    }

    let can_append = existing > 0
        && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT
        && resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|cr| cr.starts_with(&format!("bytes {existing}-")));

    let mut downloaded = if can_append { existing } else { 0 };
    let total = if can_append {
        resp.content_length()
            .map(|rem| downloaded.saturating_add(rem))
            .or(candidate.size)
    } else {
        resp.content_length().or(candidate.size)
    };
    if let Some(len) = total
        && len > MAX_PACKAGE_BYTES
    {
        return Err("update_verify_failed".to_owned());
    }

    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| {
            can_append
                .then(|| meta.as_ref().and_then(|m| m.etag.clone()))
                .flatten()
        });
    let new_meta = PartMeta {
        version: candidate.version.clone(),
        sha256: candidate.sha256.clone(),
        etag,
        total,
    };
    let _ = write_part_meta(part_path, &new_meta).await;

    let mut file = if can_append {
        tokio::fs::OpenOptions::new()
            .write(true)
            .append(true)
            .open(part_path)
            .await
            .map_err(|_| "update_failed".to_owned())?
    } else {
        tokio::fs::File::create(part_path)
            .await
            .map_err(|_| "update_failed".to_owned())?
    };

    let start = Instant::now();
    let initial_bytes = downloaded;
    let mut last_emit = start;
    let mut stream = resp.bytes_stream();

    loop {
        let next = tokio::select! {
            _ = cancel.changed() => {
                if *cancel.borrow() {
                    let _ = file.flush().await;
                    return Err("cancelled".to_owned());
                }
                continue;
            }
            item = tokio::time::timeout(Duration::from_secs(30), stream.next()) => item,
        };
        let Some(chunk_res) = next.map_err(|_| "update_network".to_owned())? else {
            break;
        };
        let chunk = chunk_res.map_err(|_| "update_network".to_owned())?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_PACKAGE_BYTES {
            return Err("update_verify_failed".to_owned());
        }
        file.write_all(&chunk)
            .await
            .map_err(|_| "update_failed".to_owned())?;

        if last_emit.elapsed() >= Duration::from_millis(90) {
            last_emit = Instant::now();
            let speed_bps =
                ((downloaded - initial_bytes) as f64 / start.elapsed().as_secs_f64()) as u64;
            let snap = UpdateState::Downloading {
                current: current_version_str().to_owned(),
                version: candidate.version.clone(),
                notes: candidate.notes.clone(),
                pub_date: candidate.pub_date.clone(),
                downloaded,
                speed_bps,
                total,
                release_url: candidate.release_url.clone(),
            };
            {
                let mut guard = mgr.inner.lock().await;
                if *cancel.borrow() {
                    let _ = file.flush().await;
                    return Err("cancelled".to_owned());
                }
                set_state(&mut guard, snap.clone());
            }
            emit_state(app, &snap);
        }
    }

    file.flush().await.map_err(|_| "update_failed".to_owned())?;
    drop(file);

    let actual_size = verify_package(part_path, candidate).await?;
    if tokio::fs::try_exists(final_path).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(final_path).await;
    }
    tokio::fs::rename(part_path, final_path)
        .await
        .map_err(|_| "update_failed".to_owned())?;
    let _ = tokio::fs::remove_file(part_meta_path(part_path)).await;
    Ok(actual_size)
}

async fn fail_download<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
    candidate: &Candidate,
    message: String,
) -> Result<UpdateState, String> {
    let err_state = UpdateState::Error {
        current: current_version_str().to_owned(),
        stage: "download".to_owned(),
        message: message.clone(),
        version: Some(candidate.version.clone()),
        notes: Some(candidate.notes.clone()),
        pub_date: candidate.pub_date.clone(),
        size: candidate.size,
        release_url: candidate.release_url.clone(),
    };
    let mut guard = mgr.inner.lock().await;
    guard.cancel_tx = None;
    set_state(&mut guard, err_state.clone());
    emit_state(app, &err_state);
    Err(message)
}

pub async fn install_update<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
) -> Result<(), String> {
    let _op = mgr.op_lock.lock().await;
    let artifact = {
        let mut guard = mgr.inner.lock().await;
        let can_install = matches!(&guard.state, UpdateState::Ready { .. })
            || matches!(&guard.state, UpdateState::Error { stage, .. } if stage == "install");
        if !can_install {
            return Err("update_not_ready".to_owned());
        }
        let Some(cached) = guard.cached.clone() else {
            return Err("update_not_ready".to_owned());
        };
        set_state(
            &mut guard,
            UpdateState::Installing {
                current: current_version_str().to_owned(),
                version: cached.candidate.version.clone(),
                notes: cached.candidate.notes.clone(),
                pub_date: cached.candidate.pub_date.clone(),
                release_url: cached.candidate.release_url.clone(),
            },
        );
        emit_state(app, &guard.state);
        cached
    };

    let verified = matches!(
        verify_package(&artifact.path, &artifact.candidate).await,
        Ok(size) if size == artifact.size
    );
    if !verified {
        let _ = tokio::fs::remove_file(&artifact.path).await;
        return fail_install_recovery(app, mgr, &artifact, "update_verify_failed".to_owned()).await;
    }

    match platform_install(app, &artifact).await {
        Ok(should_exit) => {
            if should_exit {
                // The replacement is committed. If shutdown is delayed, never offer to install it twice.
                let mut guard = mgr.inner.lock().await;
                set_state(
                    &mut guard,
                    UpdateState::RestartRequired {
                        version: artifact.candidate.version.clone(),
                    },
                );
                emit_state(app, &guard.state);
                let handle = app.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    handle.exit(0);
                });
            } else {
                let ready = ready_state(&artifact.candidate, artifact.size);
                let mut guard = mgr.inner.lock().await;
                set_state(&mut guard, ready.clone());
                emit_state(app, &ready);
            }
            Ok(())
        }
        Err(code) if code == "update_verify_failed" => {
            let _ = tokio::fs::remove_file(&artifact.path).await;
            fail_install_recovery(app, mgr, &artifact, code).await
        }
        Err(code) => fail_install(app, mgr, &artifact, code).await,
    }
}

async fn fail_install_recovery<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
    artifact: &CachedArtifact,
    message: String,
) -> Result<(), String> {
    let err_state = UpdateState::Error {
        current: current_version_str().to_owned(),
        stage: "download".to_owned(),
        message: message.clone(),
        version: Some(artifact.candidate.version.clone()),
        notes: Some(artifact.candidate.notes.clone()),
        pub_date: artifact.candidate.pub_date.clone(),
        size: artifact.candidate.size.or(Some(artifact.size)),
        release_url: artifact.candidate.release_url.clone(),
    };
    let mut guard = mgr.inner.lock().await;
    guard.cached = None;
    set_state(&mut guard, err_state.clone());
    emit_state(app, &err_state);
    Err(message)
}

async fn fail_install<R: tauri::Runtime>(
    app: &AppHandle<R>,
    mgr: &ManagerState,
    artifact: &CachedArtifact,
    message: String,
) -> Result<(), String> {
    let err_state = UpdateState::Error {
        current: current_version_str().to_owned(),
        stage: "install".to_owned(),
        message: message.clone(),
        version: Some(artifact.candidate.version.clone()),
        notes: Some(artifact.candidate.notes.clone()),
        pub_date: artifact.candidate.pub_date.clone(),
        size: Some(artifact.size),
        release_url: artifact.candidate.release_url.clone(),
    };
    let mut guard = mgr.inner.lock().await;
    set_state(&mut guard, err_state.clone());
    emit_state(app, &err_state);
    Err(message)
}

pub fn open_url<R: tauri::Runtime>(app: &AppHandle<R>, url: &str) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let allowed = safe_release_page(Some(url), &EndpointConfig::default())
        .ok_or_else(|| "invalid".to_owned())?;
    app.opener()
        .open_url(&allowed, None::<&str>)
        .map_err(|_| "external_browser_failed".to_owned())
}
