use super::{dispatch, reserve_publisher, resume_update};
use fesen_core::platform::macos::{
    netd::{HELPER_BIN_PATH, LAUNCHD_PLIST_PATH, PROTOCOL_VERSION},
    utun::{ProbeResult, probe},
};
use sha2::{Digest, Sha256};
use std::{path::Path, process::Command, time::Duration};

#[derive(serde::Serialize)]
pub struct RoutingStatus {
    state: &'static str,
    installed: bool,
    protocol_version: Option<u32>,
    expected_protocol_version: u32,
    dns_ready: bool,
}

fn status(result: ProbeResult) -> RoutingStatus {
    let (state, protocol_version, dns_ready) = match result {
        ProbeResult::Ready {
            protocol_version,
            active_session,
            dns_ready,
        } => (
            if active_session { "active" } else { "ready" },
            Some(protocol_version),
            dns_ready,
        ),
        ProbeResult::NotInstalled => ("not_installed", None, false),
        ProbeResult::Outdated { protocol_version } => ("outdated", Some(protocol_version), false),
        ProbeResult::Failed(_) => ("failed", None, false),
    };
    RoutingStatus {
        state,
        installed: protocol_version.is_some()
            || Path::new(HELPER_BIN_PATH).is_file()
            || Path::new(LAUNCHD_PLIST_PATH).is_file(),
        protocol_version,
        expected_protocol_version: PROTOCOL_VERSION,
        dns_ready,
    }
}

pub async fn routing_status() -> RoutingStatus {
    tokio::task::spawn_blocking(|| status(probe()))
        .await
        .unwrap_or_else(|_| status(ProbeResult::Failed(String::new())))
}

const FAILED: &str = "routing_failed";
const INSTALL: &str = include_str!("install.sh");
const UNINSTALL: &str = include_str!("uninstall.sh");

fn checksum(file: &Path, expected: Option<&str>) -> Result<String, String> {
    if !file.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err("routing_invalid".into());
    }
    let actual = format!(
        "{:x}",
        Sha256::digest(std::fs::read(file).map_err(|_| FAILED)?)
    );
    if expected.is_some_and(|hash| hash != actual) {
        return Err("routing_invalid".into());
    }
    Ok(actual)
}

fn administrator(install: bool) -> Command {
    let script = if install { INSTALL } else { UNINSTALL };
    // Only the fixed, embedded script is compiled as AppleScript. All values
    // cross as argv, individually shell-quoted by Standard Additions.
    let source = format!(
        r#"on run argv
    set cmd to "set --"
    repeat with arg in argv
        set cmd to cmd & " " & quoted form of (contents of arg)
    end repeat
    set cmd to cmd & linefeed & {}
    try
        do shell script cmd with administrator privileges
    on error number -128
        return "auth_denied"
    end try
    return "ok"
end run"#,
        serde_json::to_string(script).unwrap()
    );
    let mut command = Command::new("/usr/bin/osascript");
    command.args(["-e", &source, "--"]);
    command
}

fn install_command(app: &Path, uid: u32, expected: Option<&str>) -> Result<Command, String> {
    if uid == 0
        || app.extension().is_none_or(|ext| ext != "app")
        || app.starts_with("/Volumes")
        || app.iter().any(|part| part == "AppTranslocation")
    {
        return Err("routing_location".into());
    }
    let file = app.join("Contents/Helpers/fesen-netd");
    if file.canonicalize().as_ref().ok() != Some(&file) {
        return Err("routing_invalid".into());
    }
    let sha = checksum(&file, expected)?;
    let mut command = administrator(true);
    command.arg(file).arg(sha).arg(uid.to_string());
    Ok(command)
}

fn authorization_result(success: bool, stdout: &[u8], stderr: &[u8]) -> Result<(), String> {
    let reply = String::from_utf8_lossy(stdout);
    if reply.trim() == "auth_denied" || String::from_utf8_lossy(stderr).contains("(-128)") {
        Err("auth_denied".into())
    } else if success && reply.trim() == "ok" {
        Ok(())
    } else {
        Err(FAILED.into())
    }
}

fn authorize(install: bool) -> Result<(), String> {
    let mut command = if install {
        unsafe extern "C" {
            fn getuid() -> u32;
        }
        let exe = std::env::current_exe().map_err(|_| FAILED)?;
        let app = exe.ancestors().nth(3).ok_or("routing_location")?;
        install_command(app, unsafe { getuid() }, option_env!("FESEN_NETD_SHA256"))?
    } else {
        administrator(false)
    };
    let out = command.output().map_err(|_| FAILED)?;
    authorization_result(out.status.success(), &out.stdout, &out.stderr)?;
    if install {
        for _ in 0..30 {
            if matches!(probe(), ProbeResult::Ready { .. }) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        return Err(FAILED.into());
    }
    Ok(())
}

async fn authorize_change(install: bool) -> Result<(), String> {
    tokio::task::spawn_blocking(move || authorize(install))
        .await
        .unwrap_or_else(|_| Err(FAILED.into()))
}

async fn restore(mut lease: super::UpdateLease, installed: bool) -> Result<(), String> {
    let running = lease.running();
    drop(lease.publisher_lock.take());
    let resumed = resume_update(running, dispatch).await;
    if resumed["data"]["running"] != running || resumed["data"]["system_routing"] != installed {
        return Err(FAILED.into());
    }
    Ok(())
}

pub async fn install_routing() -> Result<(), String> {
    // The publisher stays up while the user decides. Keep the exclusive
    // lease so the updater cannot replace the verified source in between.
    let mut lease = reserve_publisher().await.map_err(|_| FAILED)?;
    authorize_change(true).await?;
    if let Err(error) = lease.pause().await {
        return Err(lease.failed(error).await);
    }
    restore(lease, true).await
}

pub async fn uninstall_routing() -> Result<(), String> {
    // Keep the running publisher alive while the user decides; cancelling the
    // authorization prompt must not drop active connections or shares.
    let mut lease = reserve_publisher().await.map_err(|_| FAILED)?;
    authorize_change(false).await?;
    if let Err(error) = lease.pause().await {
        return Err(lease.failed(error).await);
    }
    restore(lease, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_reports_protocol_separately_from_session() {
        let current = status(ProbeResult::Ready {
            protocol_version: PROTOCOL_VERSION,
            active_session: true,
            dns_ready: false,
        });
        assert_eq!(
            serde_json::to_value(current).unwrap(),
            serde_json::json!({
                "state": "active", "installed": true, "protocol_version": PROTOCOL_VERSION,
                "expected_protocol_version": PROTOCOL_VERSION, "dns_ready": false
            })
        );
        assert_eq!(
            status(ProbeResult::Outdated {
                protocol_version: 0
            })
            .state,
            "outdated"
        );
    }

    #[test]
    fn installation_uses_argv_and_verifies_the_embedded_digest() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().canonicalize().unwrap().join("Fesen ' test.app");
        let file = app.join("Contents/Helpers/fesen-netd");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"abc").unwrap();
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let command = install_command(&app, 501, Some(expected)).unwrap();
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args[2], "--");
        assert_eq!(args[3], file);
        assert_eq!(args[4], expected);
        assert_eq!(args[5], "501");
        assert!(!args[1].to_string_lossy().contains("Fesen ' test"));
        assert!(args[1].to_string_lossy().contains("quoted form of"));
        assert!(install_command(&app, 501, Some("wrong")).is_err());
        assert!(install_command(Path::new("/Volumes/Fesen.app"), 501, None).is_err());
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("/bin/sh", &file).unwrap();
        assert!(install_command(&app, 501, None).is_err());
    }

    #[test]
    fn authorization_cancellation_is_not_a_generic_failure() {
        assert_eq!(
            authorization_result(true, b"auth_denied\n", b"").unwrap_err(),
            "auth_denied"
        );
        assert_eq!(
            authorization_result(false, b"", b"(-128)").unwrap_err(),
            "auth_denied"
        );
        assert_eq!(
            authorization_result(false, b"", b"other").unwrap_err(),
            FAILED
        );
        assert!(authorization_result(true, b"ok\n", b"").is_ok());
    }
}
