use std::{
    fs,
    path::{Path, PathBuf},
};
use tauri::Manager;

const PREF_FILE: &str = "autostart.pref";

fn pref_path<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<PathBuf> {
    app.path()
        .app_local_data_dir()
        .ok()
        .map(|d| d.join(PREF_FILE))
}

fn read_pref(path: &Path) -> Option<bool> {
    let raw = fs::read_to_string(path).ok()?;
    match raw.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn write_pref(path: &Path, enabled: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| "internal".to_owned())?;
    }
    fs::write(path, if enabled { b"1\n" } else { b"0\n" }).map_err(|_| "internal".to_owned())
}

#[cfg(target_os = "macos")]
fn launch_agent_path() -> Option<PathBuf> {
    let home = std::env::home_dir()?;
    home.is_absolute()
        .then(|| home.join("Library/LaunchAgents/io.fesen.client.plist"))
}

#[cfg(target_os = "macos")]
fn bundle_exe_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let s = exe.to_string_lossy();
    if s.contains("/target/")
        || s.starts_with("/Volumes/")
        || s.contains("/AppTranslocation/")
        || !s.ends_with(".app/Contents/MacOS/fesen")
    {
        return None;
    }
    Some(exe)
}

#[cfg(target_os = "macos")]
fn escape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn plist_body(exe: &Path) -> String {
    let exe_esc = escape_xml(&exe.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>io.fesen.client</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe_esc}</string>
    <string>--autostart</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
fn os_registered() -> Option<bool> {
    let path = launch_agent_path()?;
    Some(path.is_file())
}

#[cfg(target_os = "macos")]
fn apply_os(enabled: bool) -> Result<(), String> {
    let Some(plist) = launch_agent_path() else {
        return Err("internal".into());
    };
    if !enabled {
        match fs::remove_file(&plist) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err("internal".into()),
        }
    }
    let Some(exe) = bundle_exe_path() else {
        return Ok(());
    };
    if let Some(parent) = plist.parent() {
        fs::create_dir_all(parent).map_err(|_| "internal".to_owned())?;
    }
    let body = plist_body(&exe);
    if fs::read_to_string(&plist).ok().as_deref() == Some(body.as_str()) {
        return Ok(());
    }
    fs::write(&plist, body).map_err(|_| "internal".to_owned())
}

#[cfg(windows)]
fn installed_exe_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if exe.to_string_lossy().contains("\\target\\") {
        return None;
    }
    fesen_core::platform::windows::shell_path(&exe).ok()
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt};
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[cfg(windows)]
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "Fesen";

#[cfg(windows)]
fn os_registered() -> Option<bool> {
    use windows_sys::Win32::{
        Foundation::ERROR_SUCCESS,
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
    };
    let subkey = wide(RUN_KEY);
    let name = wide(RUN_VALUE);
    let mut size: u32 = 0;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    Some(rc == ERROR_SUCCESS && size > 2)
}

#[cfg(windows)]
fn apply_os(enabled: bool) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
            RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
        },
    };
    let subkey = wide(RUN_KEY);
    let name = wide(RUN_VALUE);
    if !enabled {
        let mut hkey: HKEY = std::ptr::null_mut();
        let open = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if open == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if open != ERROR_SUCCESS {
            return Err("internal".into());
        }
        let del = unsafe { RegDeleteValueW(hkey, name.as_ptr()) };
        unsafe { RegCloseKey(hkey) };
        if del == ERROR_SUCCESS || del == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        return Err("internal".into());
    }
    let Some(exe) = installed_exe_path() else {
        return Ok(());
    };
    let cmd = format!("\"{}\" --autostart", exe.display());
    let data = wide(&cmd);
    let mut hkey: HKEY = std::ptr::null_mut();
    let create = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if create != ERROR_SUCCESS {
        return Err("internal".into());
    }
    let set = unsafe {
        RegSetValueExW(
            hkey,
            name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr().cast(),
            (data.len() * 2) as u32,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if set == ERROR_SUCCESS {
        Ok(())
    } else {
        Err("internal".into())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_registered() -> Option<bool> {
    Some(false)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn apply_os(_enabled: bool) -> Result<(), String> {
    Ok(())
}

pub fn init_default<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(path) = pref_path(app) else {
        return;
    };
    match read_pref(&path) {
        None => {
            #[cfg(target_os = "macos")]
            let ready = bundle_exe_path().is_some();
            #[cfg(windows)]
            let ready = installed_exe_path().is_some();
            #[cfg(not(any(windows, target_os = "macos")))]
            let ready = false;
            if ready && apply_os(true).is_ok() {
                let _ = write_pref(&path, true);
            }
        }
        Some(true) => {
            let _ = apply_os(true);
        }
        Some(false) => {
            if os_registered() == Some(true) {
                let _ = apply_os(false);
            }
        }
    }
}

pub fn setting<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    enabled: Option<bool>,
) -> Result<bool, String> {
    let path = pref_path(app).ok_or_else(|| "internal".to_owned())?;
    if let Some(val) = enabled {
        apply_os(val)?;
        write_pref(&path, val)?;
        return Ok(val);
    }
    Ok(read_pref(&path).unwrap_or_else(|| os_registered().unwrap_or(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pref_file_roundtrip_preserves_explicit_disable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PREF_FILE);
        assert_eq!(read_pref(&path), None);
        write_pref(&path, true).unwrap();
        assert_eq!(read_pref(&path), Some(true));
        write_pref(&path, false).unwrap();
        assert_eq!(read_pref(&path), Some(false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launch_agent_plist_escapes_xml_path() {
        let xml = plist_body(Path::new("/Applications/Fesen & Test.app/Contents/MacOS/fesen"));
        assert!(xml.contains("Fesen &amp; Test.app/Contents/MacOS/fesen"));
        assert!(xml.contains("<string>--autostart</string>"));
        assert!(xml.contains("<key>RunAtLoad</key>"));
    }
}
