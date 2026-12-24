use super::{Apple, Apply, Callback, Expired, TunnelIo};
use crate::{Core, ipc, platform::MTU};
use std::{
    ffi::{CStr, c_char},
    io,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

pub fn publisher_dir() -> io::Result<PathBuf> {
    std::env::home_dir()
        .filter(|p| p.is_absolute())
        .map(|p| p.join("Library/Application Support/io.fesen.client/publisher"))
        .ok_or_else(|| io::Error::other("home directory unavailable"))
}

// The updater spans two host processes and the publisher is stopped during
// the swap. Use the existing bounded event log, without starting a core.
pub fn publisher_update_event(message: &str, failed: bool) {
    if let Ok(dir) = publisher_dir() {
        let log = crate::local::Log::new(&dir);
        if failed {
            log.record("WARN", "update", message);
        } else {
            log.transition("update", message.to_owned());
        }
    }
}

struct Publisher {
    active: bool,
    running: Option<(tokio::runtime::Handle, Arc<Core>)>,
    stop_signal: Option<&'static str>,
}

impl Publisher {
    const EMPTY: Self = Self {
        active: false,
        running: None,
        stop_signal: None,
    };
}

static PUBLISHER: Mutex<Publisher> = Mutex::new(Publisher::EMPTY);

fn serve_publisher(dir: PathBuf) -> io::Result<()> {
    {
        let mut publisher = PUBLISHER.lock().unwrap();
        if publisher.active {
            return Err(io::Error::other("publisher already started"));
        }
        publisher.active = true;
    }
    struct ActiveGuard;
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            *PUBLISHER.lock().unwrap() = Publisher::EMPTY;
        }
    }
    let _active_guard = ActiveGuard;

    let runtime = runtime()?;
    let result = runtime.block_on(async {
        let endpoint = ipc::Endpoint::bind(&dir).await?;
        let host = Arc::new(Apple::new(None));
        let core = Core::new(dir, host, true)?;
        // Swift installs its signal sources before entering ph_publisher_run.
        let pending = {
            let mut publisher = PUBLISHER.lock().unwrap();
            if publisher.stop_signal.is_none() {
                publisher.running = Some((tokio::runtime::Handle::current(), core.clone()));
            }
            publisher.stop_signal
        };
        if let Some(signal) = pending {
            stop_for_signal(&core, signal);
        }
        endpoint.serve(core).await;
        Ok(())
    });
    runtime.shutdown_timeout(Duration::from_secs(4));
    result
}

#[unsafe(no_mangle)]
pub extern "C" fn ph_publisher_run() {
    let _ = publisher_dir().and_then(serve_publisher);
}

#[unsafe(no_mangle)]
pub extern "C" fn ph_publisher_changed() {
    let target = PUBLISHER.lock().unwrap().running.clone();
    if let Some((handle, core)) = target {
        handle.spawn(async move {
            core.check_network().await;
        });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ph_publisher_stop(signal: i32) {
    let signal = match signal {
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        _ => return,
    };
    let running = {
        let mut publisher = PUBLISHER.lock().unwrap();
        if publisher.stop_signal.is_some() {
            return;
        }
        publisher.stop_signal = Some(signal);
        publisher.running.take()
    };
    if let Some((_, core)) = running {
        stop_for_signal(&core, signal);
    }
}

fn stop_for_signal(core: &Core, signal: &str) {
    if !core.quit.is_cancelled() {
        core.log.record(
            "WARN",
            "core",
            &format!("publisher stopping signal={signal}"),
        );
        core.stop();
    }
}

pub struct Engine {
    core: Arc<Core>,
    host: Arc<Apple>,
    runtime: tokio::runtime::Runtime,
}

/// # Safety
/// The path is a NUL-terminated string. Callbacks and their context must remain valid until stop returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ph_core_start(
    path: *const c_char,
    context: usize,
    adjust: Apply,
    output: Callback,
    expired: Expired,
) -> *mut Engine {
    if path.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(path) = (unsafe { CStr::from_ptr(path) }).to_str() else {
        return std::ptr::null_mut();
    };
    let host = Arc::new(Apple::new(Some(TunnelIo {
        context,
        adjust,
        output,
        input: OnceLock::new(),
    })));
    let Ok(runtime) = runtime() else {
        return std::ptr::null_mut();
    };
    let core = {
        let _enter = runtime.enter();
        match Core::new(PathBuf::from(path), host.clone(), true) {
            Ok(core) => core,
            Err(_) => return std::ptr::null_mut(),
        }
    };
    let watched = core.clone();
    runtime.spawn(async move {
        watched.wait_stopped().await;
        unsafe { expired(context) };
    });
    Box::into_raw(Box::new(Engine {
        core,
        host,
        runtime,
    }))
}

struct ReplyGuard {
    context: usize,
    reply: Callback,
    sent: bool,
}

impl ReplyGuard {
    fn send(mut self, bytes: &[u8]) {
        self.sent = true;
        unsafe { (self.reply)(self.context, bytes.as_ptr(), bytes.len()) };
    }
}

impl Drop for ReplyGuard {
    fn drop(&mut self) {
        if !self.sent {
            let fallback = br#"{"error":"not_connected"}"#;
            unsafe { (self.reply)(self.context, fallback.as_ptr(), fallback.len()) };
        }
    }
}

/// # Safety
/// Engine must be live. Bytes must be readable for len bytes; reply must retain its context until called.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ph_core_call(
    engine: *mut Engine,
    bytes: *const u8,
    len: usize,
    context: usize,
    reply: Callback,
) {
    if engine.is_null() || bytes.is_null() || len > 65536 {
        unsafe { reply(context, b"{}".as_ptr(), 2) };
        return;
    }
    let engine = unsafe { &*engine };
    let data = unsafe { std::slice::from_raw_parts(bytes, len) }.to_vec();
    let core = engine.core.clone();
    let guard = ReplyGuard {
        context,
        reply,
        sent: false,
    };
    engine.runtime.spawn(async move {
        let bytes = ipc::dispatch_bytes(&core, &data).await;
        guard.send(&bytes);
    });
}

/// # Safety
/// Engine must be live and bytes readable for len bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ph_core_packet(engine: *mut Engine, bytes: *const u8, len: usize) {
    if engine.is_null() || bytes.is_null() || !(20..=MTU).contains(&len) {
        return;
    }
    let e = unsafe { &*engine };
    if let Some(tunnel) = &e.host.tunnel
        && let Some(tx) = tunnel.input.get()
    {
        let _ = tx.try_send(unsafe { std::slice::from_raw_parts(bytes, len) }.to_vec());
    }
}

/// # Safety
/// Engine must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ph_core_changed(engine: *mut Engine) {
    if let Some(e) = unsafe { engine.as_ref() } {
        let core = e.core.clone();
        e.runtime.spawn(async move {
            core.check_network().await;
        });
    }
}

/// # Safety
/// Stop once after all foreign calls into this engine have returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ph_core_stop(engine: *mut Engine) {
    if engine.is_null() {
        return;
    }
    let e = unsafe { Box::from_raw(engine) };
    e.core.stop();
    e.runtime.block_on(e.core.wait_stopped());
    e.runtime.shutdown_timeout(Duration::from_secs(4));
}

#[test]
fn publisher_preserves_only_the_first_signal_during_startup() {
    for (first, second, name) in [
        (libc::SIGTERM, libc::SIGINT, "SIGTERM"),
        (libc::SIGINT, libc::SIGTERM, "SIGINT"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        ph_publisher_stop(first);
        ph_publisher_stop(second);
        serve_publisher(dir.path().to_owned()).unwrap();
        let events = crate::local::Log::new(dir.path()).tail(10);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].message,
            format!("publisher stopping signal={name}")
        );
        assert!(!dir.path().join("ipc.json").exists());
    }
}
