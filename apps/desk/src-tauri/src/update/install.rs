use std::path::Path;
use tauri::AppHandle;

#[cfg(target_os = "macos")]
use super::updates_dir;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
pub(super) async fn platform_install<R: tauri::Runtime>(
    _app: &AppHandle<R>,
    installer_path: &Path,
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

    let installer = installer_path.to_path_buf();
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
    package_path: &Path,
) -> Result<bool, String> {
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
    let pkg = package_path.to_path_buf();
    let expected_team = codesign_team_identifier(&app_bundle);
    let stage = tokio::task::spawn_blocking(move || {
        prepare_macos_bundle(&pkg, &work_root, expected_team.as_deref())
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

    let target = app_bundle.clone();
    let swap_res = tokio::task::spawn_blocking(move || swap_macos_bundle(&stage, &target))
        .await
        .map_err(|_| "update_failed".to_owned())?;
    swap_res?;
    lease.finish();

    use std::os::unix::process::CommandExt;
    let pid = std::process::id().to_string();
    let _ = crate::macos::session_command(Path::new("/bin/sh"))
        .process_group(0)
        .args([
            "-c",
            "i=0; while kill -0 \"$1\" 2>/dev/null && [ \"$i\" -lt 80 ]; do i=$((i+1)); sleep 0.05; done; sleep 0.1; exec /usr/bin/open -n \"$2\"",
            "_",
            &pid,
            &bundle_str,
        ])
        .spawn();
    Ok(true)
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
fn codesign_team_identifier(app: &Path) -> Option<String> {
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
    let _ = std::process::Command::new("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&extracted_app)
        .status();
    if !verify_macos_app_bundle(&extracted_app, expected_team) {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err("update_verify_failed".to_owned());
    }
    Ok(stage_dir)
}

#[cfg(target_os = "macos")]
fn verify_macos_app_bundle(app: &Path, expected_team: Option<&str>) -> bool {
    let info_plist = app.join("Contents/Info.plist");
    if !app.is_dir() || !info_plist.is_file() {
        return false;
    }
    let id_ok = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(&info_plist)
        .output()
        .is_ok_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "io.fesen.client"
        });
    if !id_ok {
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
pub(super) fn swap_macos_bundle(stage_dir: &Path, target_app: &Path) -> Result<(), String> {
    let _guard = TempDirGuard(stage_dir.to_path_buf());
    let new_app = stage_dir.join("extracted/Fesen.app");
    let parent = target_app
        .parent()
        .ok_or_else(|| "update_permission".to_owned())?;
    let pid = std::process::id();
    let incoming = parent.join(format!(".Fesen.app.new.{pid}"));
    let backup = parent.join(format!(".Fesen.app.bak.{pid}"));

    if std::fs::rename(&new_app, &incoming).is_err() {
        let ditto = std::process::Command::new("/usr/bin/ditto")
            .arg(&new_app)
            .arg(&incoming)
            .status();
        if !ditto.is_ok_and(|s| s.success()) {
            let _ = std::fs::remove_dir_all(&incoming);
            return Err("update_permission".to_owned());
        }
    }

    if let Err(err) = std::fs::rename(target_app, &backup) {
        let _ = std::fs::remove_dir_all(&incoming);
        return Err(if err.kind() == std::io::ErrorKind::PermissionDenied {
            "update_permission".to_owned()
        } else {
            "update_failed".to_owned()
        });
    }
    if let Err(err) = std::fs::rename(&incoming, target_app) {
        let rollback = std::fs::rename(&backup, target_app);
        let _ = std::fs::remove_dir_all(&incoming);
        if let Err(rb_err) = rollback {
            eprintln!(
                "fesen update swap failed ({err}); rollback failed ({rb_err}); backup preserved at {}",
                backup.display()
            );
        }
        return Err("update_failed".to_owned());
    }
    let _ = std::fs::remove_dir_all(&backup);
    Ok(())
}

#[cfg(target_os = "android")]
pub(super) async fn platform_install<R: tauri::Runtime>(
    app: &AppHandle<R>,
    apk_path: &Path,
) -> Result<bool, String> {
    let path = apk_path.to_str().ok_or_else(|| "update_failed".to_owned())?;
    tauri_plugin_fesen::install_apk(app, path).await?;
    Ok(false)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "android")))]
pub(super) async fn platform_install<R: tauri::Runtime>(
    _app: &AppHandle<R>,
    _path: &Path,
) -> Result<bool, String> {
    Err("update_failed".to_owned())
}
