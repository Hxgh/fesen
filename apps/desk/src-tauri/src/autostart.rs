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
    if !crate::kit::lifecycle::is_valid_installed_exe(&exe) {
        return None;
    }
    if !exe.to_string_lossy().ends_with(".app/Contents/MacOS/fesen") {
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

#[cfg(any(target_os = "macos", test))]
fn unescape_xml(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(any(target_os = "macos", test))]
fn plist_is_enabled(raw: &str) -> bool {
    let Some(run_at_load) = raw.find("<key>RunAtLoad</key>") else {
        return false;
    };
    let after_run = &raw[run_at_load..];
    let run_true = match (after_run.find("<true/>"), after_run.find("<false/>")) {
        (Some(t), Some(f)) => t < f,
        (Some(_), None) => true,
        _ => false,
    };
    if !run_true {
        return false;
    }
    let Some(pa) = raw.find("<key>ProgramArguments</key>") else {
        return false;
    };
    let after_pa = &raw[pa..];
    let Some(start) = after_pa.find("<string>") else {
        return false;
    };
    let rest = &after_pa[start + 8..];
    let Some(end) = rest.find("</string>") else {
        return false;
    };
    let exe = unescape_xml(&rest[..end]);
    !exe.is_empty() && Path::new(&exe).exists()
}

#[cfg(target_os = "macos")]
fn os_registered() -> Option<bool> {
    let path = launch_agent_path()?;
    let Ok(raw) = fs::read_to_string(&path) else {
        return Some(false);
    };
    Some(plist_is_enabled(&raw))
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
    let tmp = plist.with_extension("plist.tmp");
    fs::write(&tmp, body).map_err(|_| "internal".to_owned())?;
    fs::rename(&tmp, &plist).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "internal".to_owned()
    })
}

#[cfg(any(windows, test))]
fn strip_verbatim_prefix(raw: &str) -> &str {
    if raw.starts_with(r"\\?\UNC\") {
        return &raw[r"\\?\UNC".len()..];
    }
    raw.strip_prefix(r"\\?\").unwrap_or(raw)
}

#[cfg(any(windows, test))]
fn extract_windows_exe(cmd: &str) -> Option<&str> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        return rest.split('"').next().filter(|s| !s.is_empty());
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(idx) = lower.find(".exe") {
        return Some(trimmed[..idx + 4].trim());
    }
    trimmed.split_whitespace().next()
}

#[cfg(windows)]
fn installed_exe_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if !crate::kit::lifecycle::is_valid_installed_exe(&exe) {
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
    if rc != ERROR_SUCCESS || size <= 2 || size > 32768 {
        return Some(false);
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2) + 1];
    let mut buf_bytes = (buf.len() * 2) as u32;
    let rc2 = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut buf_bytes,
        )
    };
    if rc2 != ERROR_SUCCESS {
        return Some(false);
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let cmd = String::from_utf16_lossy(&buf[..len]);
    let Some(exe) = extract_windows_exe(&cmd) else {
        return Some(false);
    };
    let clean = strip_verbatim_prefix(exe);
    Some(!clean.is_empty() && Path::new(clean).exists())
}

#[cfg(windows)]
fn apply_os(enabled: bool) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
            RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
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

pub fn supported() -> bool {
    std::env::current_exe()
        .ok()
        .as_deref()
        .is_some_and(crate::kit::lifecycle::is_valid_installed_exe)
}

pub fn init_default<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(path) = pref_path(app) else {
        return;
    };
    #[cfg(target_os = "macos")]
    let ready = bundle_exe_path().is_some();
    #[cfg(windows)]
    let ready = installed_exe_path().is_some();
    #[cfg(not(any(windows, target_os = "macos")))]
    let ready = false;
    match read_pref(&path) {
        None => {
            if ready && apply_os(true).is_ok() {
                let _ = write_pref(&path, true);
            }
        }
        Some(true) => {
            if ready {
                let _ = apply_os(true);
            }
        }
        Some(false) => {
            if ready && os_registered() == Some(true) {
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
        let xml = plist_body(Path::new(
            "/Applications/Fesen & Test.app/Contents/MacOS/fesen",
        ));
        assert!(xml.contains("Fesen &amp; Test.app/Contents/MacOS/fesen"));
        assert!(xml.contains("<string>--autostart</string>"));
        assert!(xml.contains("<key>RunAtLoad</key>"));
        assert!(!plist_is_enabled(&xml));

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fesen");
        fs::write(&exe, b"").unwrap();
        let active_xml = plist_body(&exe);
        assert!(plist_is_enabled(&active_xml));
        assert!(!plist_is_enabled(
            &active_xml.replace("<true/>", "<false/>")
        ));
    }

    #[test]
    fn extracts_windows_run_exe_and_strips_verbatim_prefix() {
        assert_eq!(
            extract_windows_exe(r#""\\?\C:\Program Files\Fesen\fesen.exe" --autostart"#),
            Some(r"\\?\C:\Program Files\Fesen\fesen.exe")
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Program Files\Fesen\fesen.exe"),
            r"C:\Program Files\Fesen\fesen.exe"
        );
        assert_eq!(
            extract_windows_exe(r"C:\Fesen App\fesen.exe --autostart"),
            Some(r"C:\Fesen App\fesen.exe")
        );
    }
}
