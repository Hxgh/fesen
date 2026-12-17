use crate::kit::window::{Bounds, Rect, center_in_work, compute_restore, is_valid_size};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{LogicalPosition, LogicalSize, Manager, Position, Size};

pub const DEFAULT_SIZE: (u32, u32) = (430, 740);
pub const MIN_SIZE: (u32, u32) = (360, 540);
pub const MAX_SIZE: (u32, u32) = (3840, 2400);

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: u32,
    pub height: u32,
    pub maximized: Option<bool>,
}

pub struct WindowGeometry {
    bounds_path: Option<PathBuf>,
    bounds: Mutex<WindowBounds>,
    ready: AtomicBool,
}

impl WindowGeometry {
    pub fn load<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Self {
        let bounds_path = app
            .path()
            .app_local_data_dir()
            .ok()
            .map(|d| d.join("window.json"));
        let mut initial = WindowBounds {
            x: None,
            y: None,
            width: DEFAULT_SIZE.0,
            height: DEFAULT_SIZE.1,
            maximized: Some(false),
        };
        if let Some(path) = &bounds_path
            && let Some(saved) = std::fs::read(path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<WindowBounds>(&raw).ok())
                .filter(|s| is_valid_size(s.width, s.height, MIN_SIZE, MAX_SIZE))
        {
            initial = saved;
        }
        Self {
            bounds_path,
            bounds: Mutex::new(initial),
            ready: AtomicBool::new(false),
        }
    }

    pub fn restore_window(&self, window: &tauri::WebviewWindow) {
        let saved = *self.bounds.lock().unwrap_or_else(|e| e.into_inner());
        let monitors: Vec<Rect> = window
            .available_monitors()
            .unwrap_or_default()
            .into_iter()
            .map(monitor_to_work_rect)
            .collect();
        let primary_work = window
            .primary_monitor()
            .ok()
            .flatten()
            .map(monitor_to_work_rect);

        let (rect, should_maximize) = compute_restore(
            Bounds {
                x: saved.x,
                y: saved.y,
                width: saved.width,
                height: saved.height,
                maximized: saved.maximized == Some(true),
            },
            &monitors,
            primary_work,
            MIN_SIZE,
        );

        let _ = window.set_size(Size::Logical(LogicalSize::new(
            f64::from(rect.width),
            f64::from(rect.height),
        )));
        let _ = window.set_position(Position::Logical(LogicalPosition::new(
            f64::from(rect.x),
            f64::from(rect.y),
        )));
        if should_maximize {
            let _ = window.maximize();
        }
        self.ready.store(true, Ordering::Release);
    }

    pub fn record_size(&self, width: u32, height: u32, maximized: bool) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.bounds.lock() {
            guard.maximized = Some(maximized);
            if !maximized && is_valid_size(width, height, MIN_SIZE, MAX_SIZE) {
                guard.width = width;
                guard.height = height;
            }
        }
        self.save();
    }

    pub fn record_position(&self, x: i32, y: i32) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.bounds.lock() {
            guard.x = Some(x);
            guard.y = Some(y);
        }
        self.save();
    }

    pub fn reset(&self, window: &tauri::WebviewWindow) {
        self.ready.store(false, Ordering::Release);
        if window.is_maximized().unwrap_or(false) {
            let _ = window.unmaximize();
        }
        let work = window
            .current_monitor()
            .ok()
            .flatten()
            .or_else(|| window.primary_monitor().ok().flatten())
            .map(monitor_to_work_rect)
            .unwrap_or(Rect {
                x: 0,
                y: 0,
                width: 1440,
                height: 900,
            });
        let rect = center_in_work(DEFAULT_SIZE, work);
        let _ = window.set_size(Size::Logical(LogicalSize::new(
            f64::from(rect.width),
            f64::from(rect.height),
        )));
        let _ = window.set_position(Position::Logical(LogicalPosition::new(
            f64::from(rect.x),
            f64::from(rect.y),
        )));
        if let Ok(mut guard) = self.bounds.lock() {
            *guard = WindowBounds {
                x: Some(rect.x),
                y: Some(rect.y),
                width: rect.width,
                height: rect.height,
                maximized: Some(false),
            };
        }
        if let Some(path) = &self.bounds_path {
            let _ = std::fs::remove_file(path);
        }
        self.ready.store(true, Ordering::Release);
    }

    pub fn save(&self) {
        let Some(path) = &self.bounds_path else {
            return;
        };
        let snapshot = *self.bounds.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&snapshot) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            } else {
                let _ = std::fs::write(path, &bytes);
            }
        }
    }
}

fn monitor_to_work_rect(monitor: tauri::Monitor) -> Rect {
    let scale = monitor.scale_factor().max(0.5);
    let wa = monitor.work_area();
    let pos = wa.position.to_logical::<i32>(scale);
    let size = wa.size.to_logical::<u32>(scale);
    Rect {
        x: pos.x,
        y: pos.y,
        width: size.width.max(1),
        height: size.height.max(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kit::window::{intersects_any, restore};

    #[test]
    fn restore_clamps_to_work_area_and_centers_offscreen() {
        let primary = Rect {
            x: 0,
            y: 25,
            width: 1440,
            height: 875,
        };
        let offscreen = Rect {
            x: 3200,
            y: 400,
            width: 500,
            height: 760,
        };
        assert!(!intersects_any(offscreen, &[primary]));
        let (centered, max) = compute_restore(
            Bounds {
                x: Some(offscreen.x),
                y: Some(offscreen.y),
                width: offscreen.width,
                height: offscreen.height,
                maximized: false,
            },
            &[primary],
            Some(primary),
            MIN_SIZE,
        );
        assert!(!max);
        assert_eq!(centered.x, 470);
        assert_eq!(
            centered,
            center_in_work((offscreen.width, offscreen.height), primary)
        );

        let partial = Rect {
            x: 1300,
            y: 500,
            width: 500,
            height: 760,
        };
        assert!(intersects_any(partial, &[primary]));
        let clamped = restore(partial, primary, MIN_SIZE);
        assert_eq!(
            clamped,
            Rect {
                x: 940,
                y: 140,
                width: 500,
                height: 760,
            }
        );
        assert!(is_valid_size(DEFAULT_SIZE.0, DEFAULT_SIZE.1, MIN_SIZE, MAX_SIZE));
        assert!(!is_valid_size(100, 100, MIN_SIZE, MAX_SIZE));
    }
}
