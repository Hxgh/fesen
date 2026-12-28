use super::CachedArtifact;
#[cfg(any(windows, target_os = "macos"))]
use std::path::Path;
use tauri::AppHandle;

#[cfg(target_os = "macos")]
use super::updates_dir;
#[cfg(windows)]
use std::time::{Duration, Instant};
#[cfg(target_os = "macos")]
use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    time::Duration,
};

#[cfg(windows)]
pub(super) async fn platform_install<R: tauri::Runtime>(
    _app: &AppHandle<R>,
    artifact: &CachedArtifact,
) -> Result<bool, String> {
    use fesen_core::{
        ipc,
        platform::windows::{data_dir, launch_installer, shell_path},
    };

    let exe = std::env::current_exe().map_err(|_| "update_failed".to_owned())?;
    let install_dir = exe
        .parent()
        .ok_or_else(|| "core_location".to_owned())
        .and_then(|p| shell_path(p).map_err(|_| "core_location".to_owned()))?;
    let install_str = install_dir.to_string_lossy();
    if install_str.contains(['\0', '\r', '\n']) {
        return Err("core_location".to_owned());
    }
    // NSIS requires `/D=<dir>` last and unquoted even when paths contain spaces.
    let args = format!("/P /UPDATE /R /D={install_str}");

    if let Ok(dir) = data_dir() {
        let _ = tokio::time::timeout(
            Duration::from_millis(600),
            ipc::request(&dir, &serde_json::json!({"op": "quit"})),
        )
        .await;
        wait_windows_core_release(&dir, Duration::from_millis(4500)).await;
    }

    // The core shutdown can take several seconds; recheck immediately before launch.
    super::verify_package(&artifact.path, &artifact.candidate).await?;
    let installer = artifact.path.clone();
    tokio::task::spawn_blocking(move || launch_installer(&installer, &args))
        .await
        .map_err(|_| "update_failed".to_owned())?
        .map_err(|e| e.code().to_owned())?;
    Ok(true)
}

#[cfg(windows)]
async fn wait_windows_core_release(dir: &Path, limit: Duration) {
    let lock_path = dir.join("core.lock");
    let ipc_path = dir.join("ipc.json");
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        let ipc_gone = !ipc_path.exists();
        let lock_free = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(f) => f.try_lock().is_ok(),
            Err(_) => true,
        };
        if ipc_gone && lock_free {
            tokio::time::sleep(Duration::from_millis(150)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(target_os = "macos")]
pub(super) async fn platform_install<R: tauri::Runtime>(
    app: &AppHandle<R>,
    artifact: &CachedArtifact,
) -> Result<bool, String> {
    crate::macos::ensure_update_allowed().await?;
    let exe = std::env::current_exe().map_err(|_| "update_failed".to_owned())?;
    let app_bundle = exe
        .ancestors()
        .nth(3)
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
        .map(Path::to_path_buf)
        .ok_or_else(|| "update_readonly".to_owned())?;

    let bundle_str = app_bundle.to_string_lossy();
    if bundle_str.starts_with("/Volumes/") || bundle_str.contains("/AppTranslocation/") {
        return Err("update_readonly".to_owned());
    }
    let meta = std::fs::symlink_metadata(&app_bundle).map_err(|_| "update_failed".to_owned())?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err("update_readonly".to_owned());
    }

    let work_root = updates_dir(app)?;
    let pkg = artifact.path.clone();
    let version = artifact.candidate.version.clone();
    let expected_team = codesign_team_identifier(&app_bundle);
    let stage = tokio::task::spawn_blocking(move || {
        prepare_macos_bundle(&pkg, &work_root, expected_team.as_deref(), &version)
    })
    .await
    .map_err(|_| "update_failed".to_owned())??;

    let lease = match crate::macos::prepare_update().await {
        Ok(lease) => lease,
        Err(err) => {
            let _ = std::fs::remove_dir_all(stage);
            return Err(err);
        }
    };

    let running = lease.running();
    let swap = tokio::task::spawn_blocking(move || {
        swap_macos_bundle(&stage, &app_bundle, |bundle| {
            launch_replacement(bundle, running)
        })
    })
    .await
    .unwrap_or_else(|_| Err("update_failed".to_owned()));
    let ready = match swap {
        Ok(ready) => ready,
        Err(error) => return Err(lease.failed(error).await),
    };
    lease.finish();
    tauri_plugin_single_instance::destroy(app);
    drop(ready); // EOF lets the replacement claim the singleton and start its menu.
    Ok(true)
}

#[cfg(target_os = "macos")]
const HANDOFF: &str = "--update-handoff";

// No paths, scripts, marker files or listening ports. Only the verified child
// inherits this channel. Wait for dyld and the Rust entry point before commit.
#[cfg(target_os = "macos")]
fn launch_replacement(bundle: &Path, running: bool) -> io::Result<UnixStream> {
    let (mut parent, child) = UnixStream::pair()?;
    parent.set_read_timeout(Some(Duration::from_secs(8)))?;
    let mut process = crate::macos::session_command(&bundle.join("Contents/MacOS/fesen"))
        .process_group(0)
        .arg(HANDOFF)
        .stdin(OwnedFd::from(child))
        .spawn()?;
    if let Err(err) = confirm_launch(&mut parent, running) {
        let _ = process.kill();
        let _ = process.wait();
        return Err(err);
    }
    Ok(parent)
}

#[cfg(target_os = "macos")]
pub(super) fn confirm_launch(channel: &mut UnixStream, running: bool) -> io::Result<()> {
    let mut ready = [0; 5];
    channel.read_exact(&mut ready)?;
    if ready != *b"ready" {
        return Err(io::Error::other("invalid update handoff"));
    }
    channel.write_all(&[u8::from(running)])
}

#[cfg(target_os = "macos")]
pub(super) fn await_commit(mut channel: UnixStream) -> io::Result<bool> {
    // Only the parent times out the launch. A child waiting on the inherited
    // socket is released by EOF even if the parent dies during cleanup.
    channel.peer_addr()?;
    channel.write_all(b"ready")?;
    let mut intent = [0];
    channel.read_exact(&mut intent)?;
    if intent[0] > 1 || channel.read(&mut [0])? != 0 {
        return Err(io::Error::other("invalid update handoff"));
    }
    Ok(intent[0] == 1)
}

#[cfg(target_os = "macos")]
pub(crate) fn update_handoff() -> io::Result<Option<bool>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|arg| arg != HANDOFF) {
        return Ok(None);
    }
    if args.next().is_some() {
        return Err(io::Error::other("invalid update arguments"));
    }
    await_commit(UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?)).map(Some)
}

#[cfg(target_os = "macos")]
struct TempDirGuard(PathBuf);

#[cfg(target_os = "macos")]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn codesign_team_identifier(app: &Path) -> Option<String> {
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=4"])
        .arg(app)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    for line in stderr.lines() {
        if let Some(team) = line.strip_prefix("TeamIdentifier=") {
            let trimmed = team.trim();
            if !trimmed.is_empty() && trimmed != "not set" {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn prepare_macos_bundle(
    package_path: &Path,
    work_root: &Path,
    expected_team: Option<&str>,
    version: &str,
) -> Result<PathBuf, String> {
    let stage_dir = work_root.join(format!(".stage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage_dir);
    std::fs::create_dir_all(&stage_dir).map_err(|_| "update_failed".to_owned())?;

    let ext_dir = stage_dir.join("extracted");
    std::fs::create_dir_all(&ext_dir).map_err(|_| "update_failed".to_owned())?;

    let name = package_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        let status = std::process::Command::new("/usr/bin/tar")
            .arg("-xzf")
            .arg(package_path)
            .arg("-C")
            .arg(&ext_dir)
            .status()
            .map_err(|_| "update_failed".to_owned())?;
        if !status.success() {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return Err("update_verify_failed".to_owned());
        }
    } else if name.ends_with(".dmg") {
        let mount_dir = stage_dir.join("mount");
        std::fs::create_dir_all(&mount_dir).map_err(|_| "update_failed".to_owned())?;
        let attach = std::process::Command::new("/usr/bin/hdiutil")
            .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
            .arg(&mount_dir)
            .arg(package_path)
            .output()
            .map_err(|_| "update_failed".to_owned())?;
        if !attach.status.success() {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return Err("update_verify_failed".to_owned());
        }
        let copy = std::process::Command::new("/usr/bin/ditto")
            .arg(mount_dir.join("Fesen.app"))
            .arg(ext_dir.join("Fesen.app"))
            .status();
        let _ = std::process::Command::new("/usr/bin/hdiutil")
            .args(["detach", "-quiet"])
            .arg(&mount_dir)
            .status();
        if !copy.is_ok_and(|s| s.success()) {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return Err("update_verify_failed".to_owned());
        }
    } else {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err("update_verify_failed".to_owned());
    }

    let extracted_app = ext_dir.join("Fesen.app");
    if !verify_macos_app_bundle(&extracted_app, expected_team, version) {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err("update_verify_failed".to_owned());
    }
    let _ = std::process::Command::new("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&extracted_app)
        .status();
    Ok(stage_dir)
}

#[cfg(target_os = "macos")]
fn verify_macos_app_bundle(app: &Path, expected_team: Option<&str>, version: &str) -> bool {
    let info_plist = app.join("Contents/Info.plist");
    if app.is_symlink() || !app.is_dir() || !info_plist.is_file() {
        return false;
    }
    let matches_field = |key, expected: &str| {
        std::process::Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(&info_plist)
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == expected
            })
    };
    if !matches_field("CFBundleIdentifier", "io.fesen.client")
        || !matches_field("CFBundleShortVersionString", version)
    {
        return false;
    }
    let codesign_ok = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .status()
        .is_ok_and(|s| s.success());
    if !codesign_ok {
        return false;
    }
    if let Some(team) = expected_team
        && codesign_team_identifier(app).as_deref() != Some(team)
    {
        return false;
    }
    true
}

#[cfg(target_os = "macos")]
pub(super) fn swap_macos_bundle<T>(
    stage_dir: &Path,
    target_app: &Path,
    launch: impl FnOnce(&Path) -> io::Result<T>,
) -> Result<T, String> {
    let _guard = TempDirGuard(stage_dir.to_path_buf());
    let new_app = stage_dir.join("extracted/Fesen.app");
    let parent = target_app
        .parent()
        .ok_or_else(|| "update_permission".to_owned())?;
    let pid = std::process::id();
    let backup = parent.join(format!(".Fesen.app.bak.{pid}"));
    std::fs::create_dir(&backup).map_err(|_| "update_permission".to_owned())?;
    let incoming = backup.join("Fesen.app");

    if std::fs::rename(&new_app, &incoming).is_err() {
        let ditto = std::process::Command::new("/usr/bin/ditto")
            .arg(&new_app)
            .arg(&incoming)
            .status();
        if !ditto.is_ok_and(|s| s.success()) {
            let _ = std::fs::remove_dir_all(&backup);
            return Err("update_permission".to_owned());
        }
    }

    if let Err(err) = exchange_apps(target_app, &incoming) {
        let _ = std::fs::remove_dir_all(&backup);
        return Err(if err.kind() == std::io::ErrorKind::PermissionDenied {
            "update_permission".to_owned()
        } else {
            "update_failed".to_owned()
        });
    }
    let result = launch(target_app);
    if result.is_err()
        && let Err(err) = exchange_apps(target_app, &incoming)
    {
        eprintln!(
            "fesen update rollback failed ({err}); backup preserved at {}",
            backup.display()
        );
        return Err("update_rollback_failed".to_owned());
    }
    let _ = std::fs::remove_dir_all(&backup);
    result.map_err(|_| "update_failed".to_owned())
}

// Darwin exchanges both directory entries atomically. The installed path is
// never absent, and a failed rollback cannot overwrite the known-good backup.
#[cfg(target_os = "macos")]
fn exchange_apps(installed: &Path, staged: &Path) -> io::Result<()> {
    use std::ffi::{CString, c_char};
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
    }
    const RENAME_SWAP: u32 = 0x00000002;
    let a = CString::new(installed.as_os_str().as_encoded_bytes())?;
    let b = CString::new(staged.as_os_str().as_encoded_bytes())?;
    if unsafe { renamex_np(a.as_ptr(), b.as_ptr(), RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "android")]
pub(super) async fn platform_install<R: tauri::Runtime>(
    app: &AppHandle<R>,
    artifact: &CachedArtifact,
) -> Result<bool, String> {
    let path = artifact
        .path
        .to_str()
        .ok_or_else(|| "update_failed".to_owned())?;
    tauri_plugin_fesen::install_apk(app, path).await?;
    Ok(false)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "android")))]
pub(super) async fn platform_install<R: tauri::Runtime>(
    _app: &AppHandle<R>,
    _artifact: &CachedArtifact,
) -> Result<bool, String> {
    Err("update_failed".to_owned())
}
