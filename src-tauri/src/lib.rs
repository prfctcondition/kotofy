pub mod engine;
pub mod models;
pub mod storage;

use std::sync::Arc;
use std::time::Duration;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, State};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject, INFINITE,
};

use crate::engine::EngineCoordinator;
use crate::models::{AppConfig, KeyEvent, vk::vk_to_string};
use crate::storage::StorageManager;

pub struct AppState {
    pub config: Arc<RwLock<AppConfig>>,
    pub storage: StorageManager,
    pub engine: Arc<EngineCoordinator>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub is_playing: bool,
    pub is_recording: bool,
    pub is_paused: bool,
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> AppConfig {
    state.config.read().clone()
}

#[tauri::command]
fn save_config(new_config: AppConfig, state: State<'_, AppState>) -> Result<(), String> {
    {
        let mut cfg = state.config.write();
        *cfg = new_config;
        state.storage.save(&cfg).map_err(|e| e.to_string())?;
    } // Explicitly drop write lock before calling sync_bindings() to prevent deadlock!
    state.engine.sync_bindings();
    Ok(())
}

#[tauri::command]
async fn capture_key(state: State<'_, AppState>) -> Result<Option<u32>, String> {
    let engine = state.engine.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        engine.hook.capture_single_key(Duration::from_secs(10))
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(res)
}

#[tauri::command]
fn test_play_macro(macro_idx: usize, state: State<'_, AppState>) {
    state.engine.test_play_macro(macro_idx);
}

#[tauri::command]
fn stop_playback(state: State<'_, AppState>) {
    state.engine.stop_playback();
}

#[tauri::command]
fn start_recording(state: State<'_, AppState>) {
    state.engine.start_recording();
}

#[tauri::command]
fn stop_recording(state: State<'_, AppState>) -> Vec<KeyEvent> {
    state.engine.stop_recording()
}

#[tauri::command]
fn toggle_pause(app: tauri::AppHandle, state: State<'_, AppState>) -> bool {
    let is_p = state.engine.hook.is_paused();
    let new_state = !is_p;
    state.engine.hook.set_paused(new_state);
    if new_state {
        state.engine.stop_playback();
    }
    use tauri::Emitter;
    let _ = app.emit("engine-pause-changed", new_state);
    new_state
}

#[tauri::command]
fn get_is_paused(state: State<'_, AppState>) -> bool {
    state.engine.hook.is_paused()
}

#[tauri::command]
fn set_paused(paused: bool, app: tauri::AppHandle, state: State<'_, AppState>) -> bool {
    state.engine.hook.set_paused(paused);
    if paused {
        state.engine.stop_playback();
    }
    use tauri::Emitter;
    let _ = app.emit("engine-pause-changed", paused);
    paused
}

#[tauri::command]
fn import_legacy_macros(state: State<'_, AppState>) -> AppConfig {
    let mut cfg = state.config.write();
    state.storage.import_legacy_macros(&mut cfg);
    let _ = state.storage.save(&cfg);
    let result = cfg.clone();
    drop(cfg);
    state.engine.sync_bindings();
    result
}

#[tauri::command]
fn import_macro_content(content: String, state: State<'_, AppState>) -> Result<AppConfig, String> {
    let mut cfg = state.config.write();
    crate::storage::parse_and_import_json(&content, &mut cfg)?;
    state.storage.save(&cfg).map_err(|e| e.to_string())?;
    let result = cfg.clone();
    drop(cfg);
    state.engine.sync_bindings();
    Ok(result)
}

#[tauri::command]
async fn export_koto_file(default_name: String, content: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use std::path::PathBuf;
        use windows_sys::Win32::UI::Controls::Dialogs::{
            GetSaveFileNameW, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        };

        let sanitized: String = default_name
            .trim()
            .chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
                _ => c,
            })
            .collect();
        let base_name = if sanitized.is_empty() {
            "profile.koto".to_string()
        } else if sanitized.to_lowercase().ends_with(".koto") {
            sanitized
        } else {
            format!("{sanitized}.koto")
        };

        let mut file_buf = vec![0u16; 1024];
        for (i, unit) in base_name.encode_utf16().take(file_buf.len() - 1).enumerate() {
            file_buf[i] = unit;
        }

        let filter: Vec<u16> = "Kotofy Profile (*.koto)\0*.koto\0All Files (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();
        let def_ext: Vec<u16> = "koto\0".encode_utf16().collect();
        let title: Vec<u16> = "Export Profile to .koto\0".encode_utf16().collect();

        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrDefExt = def_ext.as_ptr();
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;

        let ok = unsafe { GetSaveFileNameW(&mut ofn) };
        if ok == 0 {
            return Ok(None);
        }

        let len = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
        let selected = String::from_utf16_lossy(&file_buf[..len]);
        let mut path = PathBuf::from(&selected);
        if path.extension().is_none() {
            path.set_extension("koto");
        }
        std::fs::write(&path, content).map_err(|e| e.to_string())?;
        Ok(Some(path.to_string_lossy().into_owned()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn get_key_name(vk: u32) -> String {
    vk_to_string(vk)
}

#[tauri::command]
fn get_engine_status(state: State<'_, AppState>) -> EngineStatus {
    EngineStatus {
        is_playing: state.engine.is_playing(),
        is_recording: state.engine.is_recording.load(std::sync::atomic::Ordering::Relaxed),
        is_paused: state.engine.hook.is_paused(),
    }
}

// Native Window Management commands (100% reliable, direct OS window control)
#[tauri::command]
fn app_minimize(window: tauri::Window) {
    let _ = window.set_skip_taskbar(true);
    let _ = window.hide();
}

#[tauri::command]
fn app_toggle_maximize(window: tauri::Window) {
    if let Ok(is_max) = window.is_maximized() {
        if is_max {
            let _ = window.unmaximize();
        } else {
            let _ = window.maximize();
        }
    }
}

#[tauri::command]
fn app_start_dragging(window: tauri::Window) {
    let _ = window.start_dragging();
}

#[tauri::command]
fn app_close(window: tauri::Window) {
    let _ = window.set_skip_taskbar(true);
    let _ = window.hide();
}

#[tauri::command]
fn app_hide(window: tauri::Window) {
    let _ = window.set_skip_taskbar(true);
    let _ = window.hide();
}

struct SingleInstanceGuard {
    _mutex: HANDLE,
    show_event: HANDLE,
}

unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.show_event.is_null() {
                CloseHandle(self.show_event);
            }
            if !self._mutex.is_null() {
                CloseHandle(self._mutex);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Ensures only one Kotofy instance runs at a time.
/// Returns `Some(guard)` for the primary instance, or `None` after signaling the existing instance to show.
fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    let mutex_name = to_wide_null("Local\\Kotofy_SingleInstance_Mutex");
    let event_name = to_wide_null("Local\\Kotofy_ShowWindow_Event");

    unsafe {
        let mutex = CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr());
        if mutex.is_null() {
            // If mutex creation unexpectedly fails, avoid blocking app startup.
            return Some(SingleInstanceGuard {
                _mutex: std::ptr::null_mut(),
                show_event: std::ptr::null_mut(),
            });
        }

        let already_exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let show_event = CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr());

        if already_exists {
            if !show_event.is_null() {
                let _ = SetEvent(show_event);
                CloseHandle(show_event);
            }
            CloseHandle(mutex);
            return None;
        }

        Some(SingleInstanceGuard {
            _mutex: mutex,
            show_event,
        })
    }
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_skip_taskbar(false);
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

pub fn run() {
    let single_instance = match acquire_single_instance() {
        Some(guard) => guard,
        None => return,
    };
    let show_event_raw = single_instance.show_event as usize;

    let storage = StorageManager::new();
    let config = Arc::new(RwLock::new(storage.load_or_default()));
    let engine = Arc::new(EngineCoordinator::new(config.clone()));
    engine.start_worker();

    let engine_for_setup = engine.clone();

    let app_state = AppState {
        config,
        storage,
        engine,
    };

    tauri::Builder::default()
        .setup(move |app| {
            engine_for_setup.set_app_handle(app.handle().clone());

            // Listen for secondary instance launch signals and restore the existing window
            if show_event_raw != 0 {
                let handle = app.handle().clone();
                std::thread::Builder::new()
                    .name("kotofy-single-instance".to_string())
                    .spawn(move || {
                        let event_handle = show_event_raw as HANDLE;
                        loop {
                            let res = unsafe { WaitForSingleObject(event_handle, INFINITE) };
                            if res != WAIT_OBJECT_0 {
                                break;
                            }
                            show_main_window(&handle);
                        }
                    })
                    .ok();
            }

            // 1. Build tray context menu in English ("Open" and "Exit")
            let open_i = MenuItem::with_id(app, "open", "Open", true, None::<&str>)?;
            let exit_i = MenuItem::with_id(app, "exit", "Exit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open_i, &exit_i])?;

            // 2. High-resolution tray icon
            let tray_icon_img = app.default_window_icon().cloned()
                .or_else(|| tauri::image::Image::from_app_icon_resource(128).ok())
                .expect("failed to load high-res app icon");

            // 3. Build system tray with click handlers
            let _tray = TrayIconBuilder::new()
                .icon(tray_icon_img.clone())
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    match event.id.as_ref() {
                        "open" => {
                            show_main_window(app);
                        }
                        "exit" => {
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    // Left-click on tray icon restores and focuses the window
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;

            // 4. Ensure window runtime icon is explicitly set to the crisp high-res icon
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_icon(tray_icon_img);
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // CloseRequested on window frame -> hide to tray and remove from Windows taskbar
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.set_skip_taskbar(true);
                let _ = window.hide();
            }
        })
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            capture_key,
            test_play_macro,
            stop_playback,
            start_recording,
            stop_recording,
            toggle_pause,
            get_is_paused,
            set_paused,
            import_legacy_macros,
            import_macro_content,
            export_koto_file,
            get_key_name,
            get_engine_status,
            app_minimize,
            app_toggle_maximize,
            app_start_dragging,
            app_close,
            app_hide,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
