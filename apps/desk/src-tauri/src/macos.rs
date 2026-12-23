use fesen_core::{ipc, platform::macos::publisher_dir};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard, oneshot};

type Reply = unsafe extern "C" fn(usize, *const u8, usize);

static COMPACT_HEADER: AtomicBool = AtomicBool::new(false);
// Hold a read lease until a launch has finished, including the Swift callback.
// The updater drains those requests and excludes new starts until swap or rollback.
static REPLACED: RwLock<bool> = RwLock::const_new(false);

fn launch_lease(state: &RwLock<bool>) -> Result<RwLockReadGuard<'_, bool>, String> {
    state
        .try_read()
        .ok()
        .filter(|replaced| !**replaced)
        .ok_or_else(|| "not_connected".into())
}

unsafe extern "C" {
    fn ph_site_viewport_top(view: *mut std::ffi::c_void) -> i32;
    fn ph_host_configure_window_mode(window: *mut std::ffi::c_void, compact: i32);
    fn ph_host_call(bytes: *const u8, count: usize, mode: i32, context: usize, callback: Reply);
    fn ph_host_extension_status(context: usize, callback: Reply);
    fn ph_host_open_settings(pane: i32) -> i32;
    fn ph_host_menu_bar_setting(value: i32) -> i32;
    fn ph_host_can_route() -> i32;
    fn ph_host_notify_status(state: i32);
    fn ph_host_tray();
    fn ph_host_close_tray();
    fn ph_host_launch_publisher(context: usize, done: unsafe extern "C" fn(usize, i32));
    fn ph_host_publisher_main();
}

pub fn configure_window(window: &tauri::WebviewWindow) {
    unsafe extern "C" {
        fn pthread_main_np() -> i32;
    }
    if unsafe { pthread_main_np() == 0 } {
        return;
    }
    let compact = i32::from(COMPACT_HEADER.load(Ordering::Acquire));
    if let Ok(ns_window) = window.ns_window() {
        unsafe { ph_host_configure_window_mode(ns_window, compact) };
    }
}

pub fn set_compact_header(window: &tauri::WebviewWindow, compact: bool) {
    COMPACT_HEADER.store(compact, Ordering::Release);
    configure_window(window);
}

const SESSION_KEYS: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LC_TIME",
    "LC_NUMERIC",
    "LC_MONETARY",
    "LC_COLLATE",
];
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

// An old menu can still launch the replacement executable. Re-exec before
// opening IPC, retaining the PID monitored by that menu. A second entry is
// explicit so system-injected variables cannot cause a loop.
pub fn native_publisher() -> bool {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn getpgrp() -> i32;
    }

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_none_or(|mode| mode != "--publisher") {
        return false;
    }
    let owns_group = unsafe { getpgrp() } as u32 == std::process::id();
    let isolated = owns_group
        && std::env::current_dir().is_ok_and(|dir| dir == std::path::Path::new("/"))
        && std::env::var("PATH").is_ok_and(|path| path == SYSTEM_PATH)
        && std::env::vars_os().all(|(key, _)| {
            // CoreFoundation can set this during image loading.
            key == "__CF_USER_TEXT_ENCODING"
                || key == "PATH"
                || key.to_str().is_some_and(|key| SESSION_KEYS.contains(&key))
        });
    if isolated {
        if args.len() == 1 || matches!(&args[1..], [flag] if flag == "--session") {
            unsafe { ph_host_publisher_main() };
        }
    } else if args.len() == 1
        && let Ok(exe) = std::env::current_exe()
    {
        let mut command = session_command(&exe);
        if !owns_group {
            command.process_group(0);
        }
        let _ = command.args(["--publisher", "--session"]).exec();
    }
    true
}

pub fn session_command(exe: &std::path::Path) -> std::process::Command {
    use std::process::Stdio;
    let mut command = std::process::Command::new(exe);
    command
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir("/");
    for name in SESSION_KEYS {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

unsafe extern "C" fn launched(context: usize, ok: i32) {
    let sender = unsafe { Box::from_raw(context as *mut oneshot::Sender<bool>) };
    let _ = sender.send(ok != 0);
}

pub fn site_viewport_top(main: &tauri::Webview) -> i32 {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    if main
        .with_webview(move |w| {
            let _ = tx.send(unsafe { ph_site_viewport_top(w.inner()) });
        })
        .is_err()
    {
        return 0;
    }
    rx.recv_timeout(Duration::from_secs(1)).unwrap_or(0)
}

unsafe extern "C" fn done(context: usize, bytes: *const u8, len: usize) {
    let reply = unsafe { Box::from_raw(context as *mut oneshot::Sender<Result<Value, String>>) };
    let result = if bytes.is_null() || len > 2 * 1024 * 1024 {
        Err("internal".into())
    } else {
        serde_json::from_slice(unsafe { std::slice::from_raw_parts(bytes, len) })
            .map_err(|_| "internal".into())
    };
    let _ = reply.send(result);
}

fn notify_menu_status(reply: &Result<Value, String>) {
    use std::sync::atomic::{AtomicI32, Ordering};
    static LAST: AtomicI32 = AtomicI32::new(-1);
    let next = match reply {
        Ok(val) => {
            if val.get("unchanged").and_then(Value::as_bool) == Some(true) {
                return;
            }
            let Some(data) = val.get("data").filter(|v| v.is_object()) else {
                return;
            };
            if data["online"].as_bool() == Some(true) {
                2
            } else if data["running"].as_bool() == Some(true) {
                1
            } else {
                0
            }
        }
        Err(_) => 0,
    };
    if LAST.swap(next, Ordering::AcqRel) != next {
        unsafe { ph_host_notify_status(next) };
    }
}

pub async fn request(value: Value, launch: bool) -> Result<Value, String> {
    let start = launch || value["op"] == "attach";
    let _lease = start.then(|| launch_lease(&REPLACED)).transpose()?;
    if !can_route() {
        let res = publisher(&value, start).await;
        notify_menu_status(&res);
        return res;
    }
    let (tx, rx) = oneshot::channel();
    let mode = match (launch, value["op"] == "attach") {
        (false, false) => 0,
        (true, false) => 1,
        (false, true) => 2,
        (true, true) => 3,
    };
    let bytes = serde_json::to_vec(&value).map_err(|_| String::from("internal"))?;
    let context = Box::into_raw(Box::new(tx)) as usize;
    unsafe {
        ph_host_call(bytes.as_ptr(), bytes.len(), mode, context, done);
    }
    let res = rx.await.map_err(|_| String::from("not_connected"))?;
    notify_menu_status(&res);
    res
}

fn can_route() -> bool {
    unsafe { ph_host_can_route() != 0 }
}

pub fn is_signed() -> bool {
    can_route()
}

pub struct UpdateLease {
    replaced: RwLockWriteGuard<'static, bool>,
    _publisher_lock: Option<std::fs::File>,
}

impl UpdateLease {
    pub fn finish(mut self) {
        *self.replaced = true;
        close_tray();
    }
}

async fn lock_publisher(dir: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    use std::fs::{File, TryLockError};
    let file = match File::open(dir.join("core.lock")) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::Error(err)) => return Err(err),
            Err(TryLockError::WouldBlock) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

pub async fn prepare_update() -> Result<UpdateLease, String> {
    let mut lease = UpdateLease {
        replaced: REPLACED.write().await,
        _publisher_lock: None,
    };
    if can_route() {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            request(serde_json::json!({"op": "stop"}), false),
        )
        .await;
    } else if let Ok(dir) = publisher_dir() {
        let _ = tokio::time::timeout(
            Duration::from_millis(800),
            ipc::request(&dir, &serde_json::json!({"op": "quit"})),
        )
        .await;
        // The quit reply precedes teardown. Exclude menu starts across the
        // swap as well as GUI starts, or leave the original bundle intact.
        lease._publisher_lock = tokio::time::timeout(Duration::from_secs(4), lock_publisher(&dir))
            .await
            .map_err(|_| "update_failed")?
            .map_err(|_| "update_failed")?;
    }
    Ok(lease)
}

async fn publisher(value: &Value, start: bool) -> Result<Value, String> {
    static START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let unavailable = || String::from("not_connected");
    let dir = publisher_dir().map_err(|_| unavailable())?;
    if let Ok(reply) = ipc::request(&dir, value).await {
        return Ok(reply);
    }
    if !start {
        return Err(unavailable());
    }
    let _lock = START.lock().await;
    if let Ok(reply) = ipc::request(&dir, value).await {
        return Ok(reply);
    }
    let (tx, rx) = oneshot::channel::<bool>();
    unsafe { ph_host_launch_publisher(Box::into_raw(Box::new(tx)) as usize, launched) };
    if !rx.await.unwrap_or(false) {
        return Err(unavailable());
    }
    for _ in 0..25 {
        if let Ok(reply) = ipc::request(&dir, value).await {
            return Ok(reply);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(unavailable())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ExtensionStatus {
    pub state: String,
    pub signed: bool,
    pub extension_installed: bool,
    pub can_open_settings: bool,
    pub can_enable: bool,
    pub settings_pane: Option<String>,
}

fn fallback(signed: bool) -> ExtensionStatus {
    ExtensionStatus {
        state: if signed { "failed" } else { "unsigned" }.into(),
        signed,
        extension_installed: false,
        can_open_settings: signed,
        can_enable: signed,
        settings_pane: signed.then(|| "extensions".into()),
    }
}

pub async fn extension_status() -> ExtensionStatus {
    let (tx, rx) = oneshot::channel::<Result<Value, String>>();
    unsafe { ph_host_extension_status(Box::into_raw(Box::new(tx)) as usize, done) };
    if let Ok(Ok(Ok(value))) = tokio::time::timeout(Duration::from_secs(5), rx).await
        && let Ok(status) = serde_json::from_value(value)
    {
        return status;
    }
    fallback(can_route())
}

fn pane_id(pane: Option<&str>) -> i32 {
    i32::from(pane == Some("vpn"))
}

pub fn open_settings(pane: Option<&str>) -> Result<(), String> {
    if !can_route() {
        return Err("extension_unsigned".into());
    }
    if unsafe { ph_host_open_settings(pane_id(pane)) } != 0 {
        Ok(())
    } else {
        Err("extension_failed".into())
    }
}

pub fn tray() {
    if let Ok(_lease) = launch_lease(&REPLACED) {
        unsafe { ph_host_tray() }
    }
}

pub fn close_tray() {
    unsafe { ph_host_close_tray() }
}

pub fn menu_bar_setting(enabled: Option<bool>) -> Result<bool, String> {
    let _lease = enabled.map(|_| launch_lease(&REPLACED)).transpose()?;
    match unsafe { ph_host_menu_bar_setting(enabled.map(i32::from).unwrap_or(-1)) } {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err("internal".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn update_drains_launches_and_only_rollback_reopens_them() {
        let state = RwLock::new(false);
        let launch = launch_lease(&state).unwrap();
        assert!(state.try_write().is_err());
        drop(launch);
        let swap = state.write().await;
        assert!(launch_lease(&state).is_err());
        drop(swap);
        assert!(launch_lease(&state).is_ok());
        *state.write().await = true;
        assert!(launch_lease(&state).is_err());
    }

    #[tokio::test]
    async fn swap_waits_for_publisher_and_excludes_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = std::fs::File::create(dir.path().join("core.lock")).unwrap();
        publisher.try_lock().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(60), lock_publisher(dir.path()))
                .await
                .is_err()
        );
        publisher.unlock().unwrap();
        let lock = lock_publisher(dir.path()).await.unwrap().unwrap();
        assert!(publisher.try_lock().is_err());
        drop(lock);
        publisher.try_lock().unwrap();
    }

    #[test]
    fn parses_extension_status() {
        let value = serde_json::json!({
            "state": "profile_disabled", "signed": true, "extension_installed": true,
            "can_open_settings": true, "can_enable": true, "settings_pane": "vpn"
        });
        let status: ExtensionStatus = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(status).unwrap(), value);
    }

    #[test]
    fn unsigned_has_no_actions() {
        let status = fallback(false);
        assert_eq!(status.state, "unsigned");
        assert!(!status.signed && !status.can_open_settings && !status.can_enable);
        assert!(status.settings_pane.is_none());
    }

    #[test]
    fn maps_settings_panes() {
        assert_eq!(pane_id(Some("vpn")), 1);
        for pane in [None, Some("extensions"), Some("other")] {
            assert_eq!(pane_id(pane), 0);
        }
    }
}
