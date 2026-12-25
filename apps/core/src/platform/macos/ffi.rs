use super::{Apple, utun};
use crate::{Core, ipc};
use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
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
        let host = Arc::new(Apple::new(utun::Client::try_open().ok()));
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
