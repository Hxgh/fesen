use super::{os_dir, shell_path, wide};
use crate::{Command as CoreCommand, Core};
use std::{
    cell::Cell,
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use tokio::runtime::Handle;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, WPARAM},
    Globalization::GetUserDefaultUILanguage,
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, GetDC, ReleaseDC,
    },
    System::{
        LibraryLoader::GetModuleHandleW,
        Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        SystemInformation::GetWindowsDirectoryW,
        Threading::{
            GetCurrentThreadId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    },
    UI::{
        Shell::{
            NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
            Shell_NotifyIconW,
        },
        WindowsAndMessaging::*,
    },
};

const TRAY_MESSAGE: u32 = WM_APP + 1;
const TRAY_STATE_MESSAGE: u32 = WM_APP + 2;

unsafe fn light_taskbar() -> bool {
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let value = wide("SystemUsesLightTheme");
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    err == 0 && data != 0
}

// Bagua 32x32 monochrome tray icon:
// 2 = Gen ☶ (0b100, Life Gate / connected), 1 = Kan ☵ (0b010, connecting), 0 = Kun ☷ (0b000, Death Gate / idle).
unsafe fn gen_tray_icon(visual: u8, light: bool) -> (HICON, bool) {
    let (mask, alpha): (u8, u8) = match visual {
        2 => (0b100, 255),
        1 => (0b010, 215),
        _ => (0b000, if light { 140 } else { 132 }),
    };
    let (r, g, b) = if light {
        (17u8, 21u8, 19u8)
    } else {
        (248u8, 250u8, 252u8)
    };
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: 32,
            biHeight: -32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..BITMAPINFOHEADER::default()
        },
        ..BITMAPINFO::default()
    };
    let mut bits = std::ptr::null_mut();
    let dc = unsafe { GetDC(std::ptr::null_mut()) };
    let color = unsafe {
        CreateDIBSection(
            dc,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        )
    };
    if !dc.is_null() {
        unsafe { ReleaseDC(std::ptr::null_mut(), dc) };
    }
    if color.is_null() || bits.is_null() {
        if !color.is_null() {
            unsafe { DeleteObject(color) };
        }
        return (
            unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) },
            false,
        );
    }
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), 32 * 32 * 4) };
    pixels.fill(0);
    let mut fill_rect = |x0: usize, y0: usize, x1: usize, y1: usize, a: u8| {
        let pm = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
        let bgra = [pm(b), pm(g), pm(r), a];
        for y in y0..y1 {
            for x in x0..x1 {
                let i = (y * 32 + x) * 4;
                pixels[i..i + 4].copy_from_slice(&bgra);
            }
        }
    };
    for (bit, y0, y1) in [(4u8, 4usize, 8usize), (2, 14, 18), (1, 24, 28)] {
        if (mask & bit) != 0 {
            fill_rect(3, y0, 29, y1, alpha);
        } else {
            fill_rect(3, y0, 13, y1, alpha);
            fill_rect(19, y0, 29, y1, alpha);
        }
    }
    let mask_bits = [0u8; 32 * 4];
    let hbm_mask = unsafe { CreateBitmap(32, 32, 1, 1, mask_bits.as_ptr().cast()) };
    let icon = if hbm_mask.is_null() {
        std::ptr::null_mut()
    } else {
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: color,
        };
        unsafe { CreateIconIndirect(&ii) }
    };
    if !hbm_mask.is_null() {
        unsafe { DeleteObject(hbm_mask) };
    }
    unsafe { DeleteObject(color) };
    if icon.is_null() {
        (
            unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) },
            false,
        )
    } else {
        (icon, true)
    }
}

unsafe extern "system" fn close_gui_window(hwnd: HWND, lparam: LPARAM) -> i32 {
    let target = unsafe { &*(lparam as *const PathBuf) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid == 0 {
        return 1;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return 1;
    }
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(process) };
    if ok != 0 && len > 0 {
        let exe = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
        let matched = shell_path(&exe)
            .unwrap_or(exe)
            .to_string_lossy()
            .eq_ignore_ascii_case(&target.to_string_lossy());
        if matched {
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        }
    }
    1
}

fn close_gui(gui: &Path) {
    let target = shell_path(gui).unwrap_or_else(|_| gui.to_path_buf());
    unsafe {
        EnumWindows(
            Some(close_gui_window),
            std::ptr::from_ref::<PathBuf>(&target) as LPARAM,
        );
    }
}

fn core_visual_state(core: &Core) -> u8 {
    core.visual_state()
}

struct TrayState {
    core: Arc<Core>,
    runtime: Handle,
    gui: PathBuf,
    visual: Cell<u8>,
    icon: Cell<HICON>,
    custom_icon: Cell<bool>,
}

unsafe fn refresh_tray_icon(window: HWND, state: &TrayState, visual: u8) {
    state.visual.set(visual);
    let (next, owned) = unsafe { gen_tray_icon(visual, light_taskbar()) };
    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        uFlags: NIF_ICON,
        hIcon: next,
        ..NOTIFYICONDATAW::default()
    };
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    let old = state.icon.replace(next);
    if state.custom_icon.replace(owned) && !old.is_null() {
        unsafe { DestroyIcon(old) };
    }
}

unsafe extern "system" fn tray_window(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let creator = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(window, GWLP_USERDATA, creator.lpCreateParams as isize);
        }
        if let Some(state) =
            (GetWindowLongPtrW(window, GWLP_USERDATA) as *const TrayState).as_ref()
        {
            if message == TRAY_STATE_MESSAGE {
                refresh_tray_icon(window, state, (w & 0xff) as u8);
                return 0;
            }
            if message == WM_SETTINGCHANGE {
                refresh_tray_icon(window, state, state.visual.get());
                return 0;
            }
            if message == TRAY_MESSAGE {
                let open = || {
                    if let Ok(root) = os_dir(GetWindowsDirectoryW) {
                        let _ = Command::new(root.join("explorer.exe"))
                            .arg(&state.gui)
                            .spawn();
                    }
                };
                match l as u32 {
                    WM_LBUTTONUP => open(),
                    WM_RBUTTONUP => {
                        let menu = CreatePopupMenu();
                        let chinese = GetUserDefaultUILanguage() & 0x03ff == 0x04;
                        let status = state.core.status();
                        let (show, toggle, quit) = if chinese {
                            (
                                "打开飞弦",
                                if status.online {
                                    "断开连接"
                                } else if status.running {
                                    "取消连接"
                                } else {
                                    "连接"
                                },
                                "退出",
                            )
                        } else {
                            (
                                "Open Fesen",
                                if status.online {
                                    "Disconnect"
                                } else if status.running {
                                    "Cancel connecting"
                                } else {
                                    "Connect"
                                },
                                "Quit",
                            )
                        };
                        AppendMenuW(menu, MF_STRING, 1, wide(show).as_ptr());
                        AppendMenuW(menu, MF_STRING, 2, wide(toggle).as_ptr());
                        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                        AppendMenuW(menu, MF_STRING, 3, wide(quit).as_ptr());
                        let mut at = POINT::default();
                        GetCursorPos(&mut at);
                        SetForegroundWindow(window);
                        match TrackPopupMenu(
                            menu,
                            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                            at.x,
                            at.y,
                            0,
                            window,
                            std::ptr::null(),
                        ) {
                            1 => open(),
                            2 => {
                                let core = state.core.clone();
                                if status.online || status.running {
                                    state.runtime.spawn(async move {
                                        let _ = core.execute(CoreCommand::Stop).await;
                                    });
                                } else if status.member.is_some() {
                                    state.runtime.spawn(async move {
                                        let _ = core.execute(CoreCommand::Start).await;
                                    });
                                } else {
                                    open();
                                }
                            }
                            3 => {
                                state.core.stop();
                                close_gui(&state.gui);
                            }
                            _ => {}
                        }
                        DestroyMenu(menu);
                    }
                    _ => {}
                }
            }
        }
        DefWindowProcW(window, message, w, l)
    }
}

pub async fn tray(core: Arc<Core>, gui: PathBuf) {
    let (ready, rx) = tokio::sync::oneshot::channel::<(u32, usize)>();
    let initial = core_visual_state(&core);
    let tray_core = core.clone();
    let runtime = Handle::current();
    let thread = std::thread::spawn(move || unsafe {
        let state = TrayState {
            core: tray_core,
            runtime,
            gui,
            visual: Cell::new(initial),
            icon: Cell::new(std::ptr::null_mut()),
            custom_icon: Cell::new(false),
        };
        let instance = GetModuleHandleW(std::ptr::null());
        let name = wide("fesen-core-menu");
        let class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: name.as_ptr(),
            lpfnWndProc: Some(tray_window),
            ..WNDCLASSW::default()
        };
        if RegisterClassW(&class) == 0 {
            return;
        }
        let window = CreateWindowExW(
            0,
            name.as_ptr(),
            name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            (&state as *const TrayState).cast(),
        );
        if window.is_null() {
            return;
        }
        let mut msg = MSG::default();
        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        let (hicon, owned) = gen_tray_icon(initial, light_taskbar());
        state.icon.set(hicon);
        state.custom_icon.set(owned);
        let mut icon = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: window,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: TRAY_MESSAGE,
            hIcon: hicon,
            ..NOTIFYICONDATAW::default()
        };
        let chinese = GetUserDefaultUILanguage() & 0x03ff == 0x04;
        let tip = wide(if chinese { "飞弦" } else { "Fesen" });
        icon.szTip[..tip.len()].copy_from_slice(&tip);
        Shell_NotifyIconW(NIM_ADD, &icon);
        let _ = ready.send((GetCurrentThreadId(), window as usize));
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Shell_NotifyIconW(NIM_DELETE, &icon);
        let old = state.icon.replace(std::ptr::null_mut());
        if state.custom_icon.replace(false) && !old.is_null() {
            DestroyIcon(old);
        }
        DestroyWindow(window);
    });
    if let Ok((id, hwnd)) = rx.await {
        let mut last = initial;
        let mut changes = core.subscribe_changes();
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let stopped = core.wait_stopped();
        tokio::pin!(stopped);
        loop {
            tokio::select! {
                () = &mut stopped => break,
                Ok(()) = changes.changed() => {}
                _ = tick.tick() => {}
            }
            let current = core_visual_state(&core);
            if current != last {
                last = current;
                unsafe { PostMessageW(hwnd as HWND, TRAY_STATE_MESSAGE, usize::from(current), 0) };
            }
        }
        unsafe {
            PostThreadMessageW(id, WM_QUIT, 0, 0);
        }
    }
    let _ = tokio::task::spawn_blocking(move || thread.join().is_ok()).await;
}
