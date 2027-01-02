use serde_json::{Value, json};
use std::sync::Arc;
#[cfg(any(windows, target_os = "macos"))]
use std::time::Duration;

#[cfg(any(windows, target_os = "macos"))]
use tauri::Manager;

#[allow(dead_code)]
mod kit {
    pub mod lifecycle;
    pub mod update_verify;
    pub mod updater;
    pub mod window;
}

#[cfg(target_os = "android")]
mod android;
#[cfg(any(windows, target_os = "macos"))]
mod autostart;
#[cfg(target_os = "macos")]
mod macos;
mod site;
mod update;
#[cfg(any(windows, target_os = "macos"))]
mod window;
#[cfg(windows)]
mod windows;

#[tauri::command]
async fn update_state(
    window: tauri::Webview,
    updater: tauri::State<'_, Arc<update::ManagerState>>,
) -> Result<update::UpdateState, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    Ok(updater.snapshot().await)
}

#[tauri::command]
async fn check_update(
    window: tauri::Webview,
    app: tauri::AppHandle,
    updater: tauri::State<'_, Arc<update::ManagerState>>,
    silent: Option<bool>,
) -> Result<update::UpdateState, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    Ok(update::check_update(&app, &updater, silent.unwrap_or(false)).await)
}

#[tauri::command]
async fn download_update(
    window: tauri::Webview,
    app: tauri::AppHandle,
    updater: tauri::State<'_, Arc<update::ManagerState>>,
) -> Result<update::UpdateState, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    update::download_update(app, updater.inner().clone()).await
}

#[tauri::command]
async fn pause_update(
    window: tauri::Webview,
    app: tauri::AppHandle,
    updater: tauri::State<'_, Arc<update::ManagerState>>,
) -> Result<update::UpdateState, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    Ok(update::pause_update(&app, &updater).await)
}

#[tauri::command]
async fn cancel_update(
    window: tauri::Webview,
    app: tauri::AppHandle,
    updater: tauri::State<'_, Arc<update::ManagerState>>,
) -> Result<update::UpdateState, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    Ok(update::cancel_update(&app, &updater).await)
}

#[tauri::command]
async fn install_update(
    window: tauri::Webview,
    app: tauri::AppHandle,
    updater: tauri::State<'_, Arc<update::ManagerState>>,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    update::install_update(&app, &updater).await
}

#[tauri::command]
async fn open_url(
    window: tauri::Webview,
    app: tauri::AppHandle,
    url: String,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    update::open_url(&app, &url)
}

// The hidden WebView boots concurrently with native autostart. Hand it the
// first attach result instead of launching/elevating the core a second time.
#[cfg(any(windows, target_os = "macos"))]
struct AutostartAttach(std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Value>>>);

#[cfg(any(windows, target_os = "macos"))]
fn retrying_in_background(start: &Value, status: &Value) -> bool {
    start["error"] == "not_connected"
        && status["data"]["running"] == true
        && status["data"]["background"] == true
}

#[tauri::command]
async fn core_command(
    window: tauri::Webview,
    app: tauri::AppHandle,
    request: Value,
    launch: bool,
) -> Value {
    if window.label() != "main" {
        return json!({ "error": "unauthorized" });
    }
    #[cfg(any(windows, target_os = "macos"))]
    if request["op"] == "attach"
        && let Some(startup) = app.try_state::<AutostartAttach>()
    {
        let pending = startup.0.lock().unwrap().take();
        if let Some(rx) = pending {
            let mut reply = rx
                .await
                .unwrap_or_else(|_| json!({"error": "not_connected"}));
            reply["autostart"] = Value::Bool(true);
            return reply;
        }
    }
    match call(&app, request, launch).await {
        Ok(result) => result,
        Err(error) => json!({ "error": error }),
    }
}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn routing_status(window: tauri::Webview) -> Result<macos::RoutingStatus, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    Ok(macos::routing_status().await)
}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn install_routing(window: tauri::Webview) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    macos::install_routing().await
}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn uninstall_routing(window: tauri::Webview) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    macos::uninstall_routing().await
}

#[cfg(any(windows, target_os = "macos"))]
#[tauri::command]
fn autostart_supported() -> bool {
    autostart::supported()
}

#[cfg(any(windows, target_os = "macos"))]
#[tauri::command]
async fn auto_start_setting(
    window: tauri::Webview,
    app: tauri::AppHandle,
    enabled: Option<bool>,
) -> Result<bool, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    autostart::setting(&app, enabled)
}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn menu_bar_setting(
    window: tauri::Webview,
    app: tauri::AppHandle,
    enabled: Option<bool>,
) -> Result<bool, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(macos::menu_bar_setting(enabled));
    })
    .map_err(|_| "internal")?;
    rx.await.map_err(|_| "internal")?
}

#[cfg(target_os = "macos")]
async fn call(_app: &tauri::AppHandle, request: Value, launch: bool) -> Result<Value, String> {
    macos::request(request, launch).await
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn local_network_permission(
    window: tauri::Webview,
    app: tauri::AppHandle,
    request: bool,
) -> Result<String, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    tauri_plugin_fesen::local_network(&app, request).await
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn battery_optimization(
    window: tauri::Webview,
    app: tauri::AppHandle,
    request: bool,
) -> Result<String, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    tauri_plugin_fesen::battery_optimization(&app, request).await
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn add_quick_tile(window: tauri::Webview, app: tauri::AppHandle) -> Result<String, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    tauri_plugin_fesen::add_tile(&app).await
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn sync_android_theme(
    window: tauri::Webview,
    app: tauri::AppHandle,
    mode: String,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    tauri_plugin_fesen::set_theme(&app, &mode).await
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn android_move_to_back(window: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    tauri_plugin_fesen::move_to_back(&app).await
}

#[cfg(target_os = "android")]
async fn call(app: &tauri::AppHandle, request: Value, launch: bool) -> Result<Value, String> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || tauri_plugin_fesen::request(&app, request, launch))
        .await
        .map_err(|_| "not_connected".to_owned())?
}

#[cfg(any(windows, target_os = "macos"))]
#[tauri::command]
fn reset_window_bounds(window: tauri::WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    if let Some(geometry) = window.try_state::<window::WindowGeometry>() {
        geometry.reset(&window);
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
#[tauri::command]
fn set_header_style(window: tauri::WebviewWindow, style: String) -> Result<String, String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    let compact = style.trim().eq_ignore_ascii_case("compact");
    let normalized = if compact { "compact" } else { "standard" }.to_owned();
    #[cfg(target_os = "macos")]
    {
        let app = window.app_handle().clone();
        let _ = app.run_on_main_thread(move || {
            macos::set_compact_header(&window, compact);
        });
    }
    #[cfg(windows)]
    let _ = (window, compact);
    Ok(normalized)
}

#[cfg(windows)]
#[tauri::command]
async fn sync_snap_button(
    window: tauri::WebviewWindow,
    rect: windows::SnapRect,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized".into());
    }
    windows::sync_snap_button(&window, rect)
}

#[cfg(windows)]
async fn call(_app: &tauri::AppHandle, request: Value, launch: bool) -> Result<Value, String> {
    use fesen_core::{
        ipc,
        platform::windows::{data_dir, elevate, verify_core},
    };
    static START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let error = || String::from("not_connected");
    let dir = data_dir().map_err(|_| error())?;
    if let Ok(reply) = ipc::request(&dir, &request).await {
        return Ok(reply);
    }
    if !launch {
        return Err(error());
    }
    let _lock = START.lock().await;
    if let Ok(reply) = ipc::request(&dir, &request).await {
        return Ok(reply);
    }
    let core = std::env::current_exe()
        .map_err(|_| error())?
        .with_file_name("fesen-core.exe");
    verify_core(&core).map_err(|e| String::from(e.code()))?;
    tauri::async_runtime::spawn_blocking(move || elevate(&core))
        .await
        .map_err(|_| error())?
        .map_err(|e| String::from(e.code()))?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Ok(reply) = ipc::request(&dir, &request).await {
            return Ok(reply);
        }
    }
    Err(error())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "android")))]
async fn call(_app: &tauri::AppHandle, _request: Value, _launch: bool) -> Result<Value, String> {
    Err(String::from("not_connected"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "macos")]
    if macos::native_publisher() {
        return;
    }
    #[cfg(target_os = "macos")]
    let Ok(update_running) = update::update_handoff() else {
        return;
    };
    let app = tauri::Builder::default();
    #[cfg(any(windows, target_os = "macos"))]
    let app = app.plugin(tauri_plugin_single_instance::init(|app, _args, _| {
        #[cfg(target_os = "macos")]
        if let [_, mode, url] = _args.as_slice()
            && mode == "--fesen-join"
            && url.starts_with("fesen://join?")
            && url.len() <= 1024
        {
            use tauri::Emitter;
            let _ = app.emit_to("main", "deep-link://new-url", [url]);
        }
        if (!_args.iter().any(|a| a == "--autostart") || _args.iter().any(|a| a == "--fesen-join"))
            && let Some(window) = app.get_window("main")
        {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
    }));
    #[cfg(target_os = "android")]
    let app = app.plugin(tauri_plugin_fesen::init());
    let app = app
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        );
    #[cfg(target_os = "macos")]
    let app = app.invoke_handler(tauri::generate_handler![
        core_command,
        site::open_site,
        site::site_view,
        site::service_action,
        update_state,
        check_update,
        download_update,
        pause_update,
        cancel_update,
        install_update,
        open_url,
        routing_status,
        install_routing,
        uninstall_routing,
        menu_bar_setting,
        autostart_supported,
        auto_start_setting,
        reset_window_bounds,
        set_header_style
    ]);
    #[cfg(target_os = "android")]
    let app = app.invoke_handler(tauri::generate_handler![
        core_command,
        site::open_site,
        site::site_view,
        site::service_action,
        update_state,
        check_update,
        download_update,
        pause_update,
        cancel_update,
        install_update,
        open_url,
        add_quick_tile,
        local_network_permission,
        battery_optimization,
        sync_android_theme,
        android_move_to_back
    ]);
    #[cfg(windows)]
    let app = app.invoke_handler(tauri::generate_handler![
        core_command,
        site::open_site,
        site::site_view,
        site::service_action,
        update_state,
        check_update,
        download_update,
        pause_update,
        cancel_update,
        install_update,
        open_url,
        sync_snap_button,
        autostart_supported,
        auto_start_setting,
        reset_window_bounds,
        set_header_style
    ]);
    #[cfg(not(any(windows, target_os = "macos", target_os = "android")))]
    let app = app.invoke_handler(tauri::generate_handler![
        core_command,
        site::open_site,
        site::site_view,
        site::service_action,
        update_state,
        check_update,
        download_update,
        pause_update,
        cancel_update,
        install_update,
        open_url
    ]);
    let app = app.manage(Arc::new(update::ManagerState::new()));
    // Install the receiver before Tauri creates the WebView. The update's
    // actual running state wins over the user's cold-start preference.
    #[cfg(target_os = "macos")]
    let (handoff, pending) = update_running
        .map(|running| {
            let (attached, pending) = tokio::sync::oneshot::channel();
            (Some((running, attached)), Some(pending))
        })
        .unwrap_or_default();
    #[cfg(windows)]
    let pending = None;
    #[cfg(any(windows, target_os = "macos"))]
    let app = app.manage(AutostartAttach(std::sync::Mutex::new(pending)));
    let app = app.setup(move |app| {
        let cleanup_handle = app.handle().clone();
        tauri::async_runtime::spawn(async move {
            update::cleanup_stale_updates(cleanup_handle).await;
        });
        #[cfg(any(windows, target_os = "macos"))]
        {
            autostart::init_default(app.handle());
            let geometry = window::WindowGeometry::load(app.handle());
            if let Some(window) = app.get_webview_window("main") {
                geometry.restore_window(&window);
                #[cfg(target_os = "macos")]
                macos::configure_window(&window);
                #[cfg(windows)]
                windows::configure_webview(&window);
            }
            app.manage(geometry);
            #[cfg(target_os = "macos")]
            {
                if macos::menu_bar_setting(None).unwrap_or(true) {
                    macos::tray();
                } else {
                    macos::close_tray();
                }
                if let Some((running, attached)) = handoff {
                    tauri::async_runtime::spawn(async move {
                        let _ = attached.send(macos::accept_update(running).await);
                    });
                }
            }
            let autostart_launch = std::env::args_os().any(|a| a == "--autostart");
            if !autostart_launch {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            } else {
                let handle = app.handle().clone();
                #[cfg(windows)]
                if !fesen_core::platform::windows::should_autostart_connect() {
                    if !handle
                        .get_webview_window("main")
                        .is_some_and(|w| w.is_visible().unwrap_or(false))
                    {
                        handle.exit(0);
                    }
                    return Ok(());
                }
                let (attached, pending) = tokio::sync::oneshot::channel();
                app.state::<AutostartAttach>()
                    .0
                    .lock()
                    .unwrap()
                    .replace(pending);
                tauri::async_runtime::spawn(async move {
                    let show_window = || {
                        if let Some(window) = handle.get_webview_window("main") {
                            let _ = window.unminimize();
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    };
                    let reply = call(&handle, json!({"op": "attach"}), true)
                        .await
                        .unwrap_or_else(|error| json!({"error": error}));
                    let Some(data) = reply.get("data").filter(|v| v.is_object()) else {
                        let _ = attached.send(reply);
                        show_window();
                        return;
                    };
                    let signed_in = data.get("member").is_some_and(|v| v.is_string());
                    let auto_connect =
                        data.get("auto_connect").and_then(Value::as_bool) != Some(false);
                    if !signed_in || !auto_connect {
                        let _ = attached.send(reply);
                        #[cfg(target_os = "macos")]
                        if macos::menu_bar_setting(None).unwrap_or(true) {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(1),
                                call(&handle, json!({"op": "detach"}), false),
                            )
                            .await;
                            macos::tray();
                            if !handle
                                .get_webview_window("main")
                                .is_some_and(|w| w.is_visible().unwrap_or(false))
                            {
                                handle.exit(0);
                            }
                            return;
                        }
                        show_window();
                        return;
                    }
                    let start = call(&handle, json!({"op": "start"}), false).await;
                    if let Ok(start) = start {
                        if start["data"].is_object() {
                            let _ = attached.send(start);
                        } else {
                            let status = call(&handle, json!({"op": "status", "ui": false}), false)
                                .await
                                .unwrap_or(Value::Null);
                            let retrying = retrying_in_background(&start, &status);
                            let _ = attached.send(if status["data"].is_object() {
                                status
                            } else {
                                start
                            });
                            if !retrying {
                                show_window();
                                return;
                            }
                        }
                    } else {
                        let _ = attached.send(json!({"error": "not_connected"}));
                        show_window();
                        return;
                    }
                    if handle
                        .get_webview_window("main")
                        .is_some_and(|w| w.is_visible().unwrap_or(false))
                    {
                        return;
                    }
                    #[cfg(target_os = "macos")]
                    if !macos::menu_bar_setting(None).unwrap_or(true) {
                        show_window();
                        return;
                    }
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        call(&handle, json!({"op": "detach"}), false),
                    )
                    .await;
                    if handle
                        .get_webview_window("main")
                        .is_some_and(|w| w.is_visible().unwrap_or(false))
                    {
                        let _ = call(&handle, json!({"op": "attach"}), false).await;
                        return;
                    }
                    #[cfg(target_os = "macos")]
                    if macos::menu_bar_setting(None).unwrap_or(true) {
                        macos::tray();
                    }
                    let visible = handle
                        .get_webview_window("main")
                        .is_some_and(|w| w.is_visible().unwrap_or(false));
                    if visible {
                        let _ = call(&handle, json!({"op": "attach"}), false).await;
                    } else {
                        handle.exit(0);
                    }
                });
            }
        }
        Ok(())
    });
    #[cfg(any(windows, target_os = "macos"))]
    let app = app.on_window_event(|window, event| {
        if window.label() != "main" {
            return;
        }
        match event {
            tauri::WindowEvent::Resized(size) => {
                #[cfg(target_os = "macos")]
                if let Some(wv) = window.app_handle().get_webview_window(window.label()) {
                    macos::configure_window(&wv);
                }
                if window.is_visible().unwrap_or(false)
                    && !window.is_minimized().unwrap_or(false)
                    && !window.is_fullscreen().unwrap_or(false)
                    && let Some(geometry) = window.try_state::<window::WindowGeometry>()
                {
                    let scale = window.scale_factor().unwrap_or(1.0).max(0.5);
                    let logical = size.to_logical::<u32>(scale);
                    let maximized = window.is_maximized().unwrap_or(false);
                    geometry.record_size(logical.width, logical.height, maximized);
                }
            }
            tauri::WindowEvent::Moved(pos) => {
                if window.is_visible().unwrap_or(false)
                    && !window.is_minimized().unwrap_or(false)
                    && !window.is_fullscreen().unwrap_or(false)
                    && !window.is_maximized().unwrap_or(false)
                    && let Some(geometry) = window.try_state::<window::WindowGeometry>()
                {
                    let scale = window.scale_factor().unwrap_or(1.0).max(0.5);
                    let logical = pos.to_logical::<i32>(scale);
                    geometry.record_position(logical.x, logical.y);
                }
            }
            tauri::WindowEvent::Focused(_) => {
                #[cfg(target_os = "macos")]
                if let Some(wv) = window.app_handle().get_webview_window(window.label()) {
                    macos::configure_window(&wv);
                }
            }
            tauri::WindowEvent::CloseRequested { api, .. } => {
                #[cfg(target_os = "macos")]
                if macos::updating() {
                    api.prevent_close();
                    return;
                }
                if let Some(geometry) = window.try_state::<window::WindowGeometry>() {
                    geometry.save();
                }
                api.prevent_close();
                let handle = window.app_handle().clone();
                #[cfg(target_os = "macos")]
                let keep_menu = macos::menu_bar_setting(None).unwrap_or(true);
                tauri::async_runtime::spawn(async move {
                    #[cfg(target_os = "macos")]
                    let op = if keep_menu { "detach" } else { "quit" };
                    #[cfg(not(target_os = "macos"))]
                    let op = "detach";
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        call(&handle, json!({"op": op}), false),
                    )
                    .await;
                    #[cfg(target_os = "macos")]
                    if keep_menu {
                        macos::tray();
                    } else {
                        macos::close_tray();
                    }
                    handle.exit(0);
                });
            }
            _ => {}
        }
    });
    app.build(tauri::generate_context!())
        .expect("无法启动飞弦（Fesen）")
        .run(|_, _event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::ExitRequested {
                code: None, api, ..
            } = _event
                && macos::updating()
            {
                api.prevent_exit();
            }
        });
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn only_background_network_retries_can_hide_autostart_errors() {
        use super::retrying_in_background;
        use serde_json::json;

        let network = json!({"error": "not_connected"});
        let running = json!({"data": {"running": true, "background": true}});
        assert!(retrying_in_background(&network, &running));
        for error in ["unauthorized", "device_revoked", "core_missing", "internal"] {
            assert!(!retrying_in_background(&json!({"error": error}), &running));
        }
        assert!(!retrying_in_background(&network, &Value::Null));
        for (running, background) in [(false, true), (true, false)] {
            let status = json!({"data": {"running": running, "background": background}});
            assert!(!retrying_in_background(&network, &status));
        }
    }

    #[test]
    fn windows_window_config_matches_main_dimensions_and_uses_custom_titlebar() {
        let base: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let win: Value = serde_json::from_str(include_str!("../tauri.windows.conf.json")).unwrap();
        let base_win = &base["app"]["windows"][0];
        let win_win = &win["app"]["windows"][0];
        for key in [
            "label",
            "width",
            "height",
            "minWidth",
            "minHeight",
            "center",
        ] {
            assert_eq!(base_win[key], win_win[key], "mismatch on {key}");
        }
        assert_eq!(win_win["decorations"], false);
        assert!(win_win.get("shadow").is_none());
    }
}
