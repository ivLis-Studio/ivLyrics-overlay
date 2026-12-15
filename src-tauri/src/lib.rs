use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
mod fullscreen;
#[cfg(target_os = "linux")]
mod linux_overlay;
mod polling;
mod server;
mod sources;
#[cfg(target_os = "windows")]
mod windows_transparency;
#[cfg(all(test, target_os = "windows"))]
mod windows_transparency_test;
use polling::{poll_interval, IdleTimer};
use sources::{SourceHub, Update};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, Runtime};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{HWND, POINT};
#[cfg(target_os = "windows")]
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE,
};

/// Whether the overlay is hidden and whether a full-screen app is in front.
#[derive(Default)]
struct OverlayVisibility {
    hidden: AtomicBool,
    fullscreen_app: AtomicBool,
}

#[cfg(target_os = "windows")]
fn raise_overlay_topmost(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

// A hidden overlay used to stay on screen fully transparent. Any window left
// over a game keeps Windows from presenting it directly, which turns off frame
// generation (DLSS Frame Generation, AMD Fluid Motion Frames), so a hidden
// overlay now leaves the screen. It returns without taking focus from the game.
#[tauri::command]
async fn set_overlay_hidden(
    app: AppHandle,
    visibility: tauri::State<'_, Arc<OverlayVisibility>>,
    hidden: bool,
) -> Result<(), String> {
    visibility.hidden.store(hidden, Ordering::Relaxed);
    #[cfg(target_os = "windows")]
    {
        let window = app
            .get_webview_window("main")
            .ok_or_else(|| "overlay window not found".to_string())?;
        let hwnd = window.hwnd().map_err(|e| e.to_string())?;
        let hwnd = HWND(hwnd.0 as *mut _);
        unsafe {
            let _ = ShowWindow(hwnd, if hidden { SW_HIDE } else { SW_SHOWNOACTIVATE });
        }
        if !hidden {
            raise_overlay_topmost(hwnd);
            refresh_windows_overlay_transparency(&window);
        }
    }
    #[cfg(target_os = "linux")]
    {
        let window = app
            .get_webview_window("main")
            .ok_or_else(|| "overlay window not found".to_string())?;
        if hidden {
            window.hide().map_err(|e| e.to_string())?;
        } else {
            // show() maps the window without taking focus from the app below.
            window.show().map_err(|e| e.to_string())?;
            let _ = window.set_always_on_top(true);
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let _ = app;
    Ok(())
}

#[tauri::command]
fn get_fullscreen_app_active(visibility: tauri::State<'_, Arc<OverlayVisibility>>) -> bool {
    visibility.fullscreen_app.load(Ordering::Relaxed)
}

// Track info from Spotify
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_art: Option<String>,
    pub duration: u64,
}

// Timed lyric syllable for karaoke rendering
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricSyllable {
    pub start_time: i64,
    #[serde(default)]
    pub end_time: Option<i64>,
    pub text: String,
}

// A timed vocal lane. Lead and background lanes may overlap.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricVocalPart {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub speaker_color: Option<String>,
    #[serde(default)]
    pub speaker_fallback: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub phonetic: Option<String>,
    #[serde(default)]
    pub translation: Option<String>,
    #[serde(default)]
    pub syllables: Vec<LyricSyllable>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricVocals {
    pub lead: LyricVocalPart,
    #[serde(default)]
    pub background: Vec<LyricVocalPart>,
}

// Single lyric line
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricLine {
    pub start_time: i64,
    pub end_time: Option<i64>,
    pub text: String, // Original text
    #[serde(default)]
    pub pron_text: Option<String>, // Phonetic/romanized text
    #[serde(default)]
    pub trans_text: Option<String>, // Translation text
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub speaker_color: Option<String>,
    #[serde(default)]
    pub speaker_fallback: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub syllables: Vec<LyricSyllable>, // Optional karaoke timing
    #[serde(default)]
    pub vocals: Option<LyricVocals>, // Optional overlapping vocal lanes
}

// Full lyrics data payload
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricsData {
    /// Names the sending program. Unnamed senders are told apart by origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub track_uri: Option<String>,
    pub track: TrackInfo,
    pub lyrics: Vec<LyricLine>,
    pub is_synced: bool,
}

// Progress sync data
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub track_uri: Option<String>,
    pub position: u64,
    pub is_playing: bool,
    /// Sender-side sample time, in Unix milliseconds, increasing per source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_at_ms: Option<u64>,
    /// Increments at a seek and stays on later reports, including reconnects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seek_revision: Option<u64>,
    /// How often the sender repeats unchanged progress. The overlay waits a
    /// little over two intervals before treating the sender as gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_ms: Option<u64>,
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub remaining: Option<f64>,
    #[serde(default)]
    pub next_track: Option<NextTrackInfo>,
}

// Next track info for preview
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NextTrackInfo {
    pub title: String,
    pub artist: String,
    pub album_art: Option<String>,
}

// Events to emit to frontend
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricsEvent {
    pub lyrics_data: LyricsData,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEvent {
    pub progress_data: ProgressData,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lyrics_data: Option<LyricsData>,
}

/// Another sender is shown: the window replaces what it displays.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceChangeEvent {
    pub lyrics_data: Option<LyricsData>,
    pub progress_data: Option<ProgressData>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct LatestPayloads {
    lyrics_data: Option<LyricsData>,
    progress_data: Option<ProgressData>,
}

// HTTP Server port state
struct HttpServerPort {
    port: u16,
}

// Internal state for lock logic
struct AppLockState {
    is_locked: bool,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    is_interactive: bool, // Track current interactive state to avoid spamming calls
    unlock_wait_time: f32,     // Wait time in seconds before progress starts
    unlock_hold_time: f32,     // Hold time in seconds to complete unlock
    enable_hover_unlock: bool, // Enable/disable hover unlock feature
    enable_auto_lock: bool,    // Enable/disable auto-lock when idle after unlock
    auto_lock_delay: f32, // Delay in seconds before auto-locking (when no movement after unlock)
    language: String,     // Current language setting ("ko" or "en")
}

// Localized tray menu strings
struct TrayStrings {
    quit: &'static str,
    settings: &'static str,
    reset_pos: &'static str,
    toggle_lock: &'static str,
    devtools: &'static str,
}

fn get_tray_strings(lang: &str) -> TrayStrings {
    match lang {
        "ko" => TrayStrings {
            quit: "종료",
            settings: "설정",
            reset_pos: "위치 초기화",
            toggle_lock: "잠금 전환",
            devtools: "개발자 도구",
        },
        _ => TrayStrings {
            quit: "Quit",
            settings: "Settings",
            reset_pos: "Reset Position",
            toggle_lock: "Lock/Unlock",
            devtools: "DevTools",
        },
    }
}

// Load language setting from config file
fn load_language_setting() -> String {
    if let Some(config_dir) = dirs::config_dir() {
        let config_path = config_dir.join("ivlyrics-overlay").join("language.txt");
        if let Ok(content) = std::fs::read_to_string(&config_path) {
            let lang = content.trim().to_string();
            if lang == "ko" || lang == "en" {
                return lang;
            }
        }
    }
    "ko".to_string() // Default to Korean
}

// Load startMinimized setting from localStorage (via config file)
fn load_start_minimized_setting() -> bool {
    if let Some(config_dir) = dirs::config_dir() {
        let config_path = config_dir
            .join("ivlyrics-overlay")
            .join("start_minimized.txt");
        if let Ok(content) = std::fs::read_to_string(&config_path) {
            return content.trim() == "true";
        }
    }
    false // Default: open settings window on startup
}

// Save startMinimized setting to config file
fn save_start_minimized_setting(minimized: bool) -> Result<(), String> {
    if let Some(config_dir) = dirs::config_dir() {
        let app_config_dir = config_dir.join("ivlyrics-overlay");

        if !app_config_dir.exists() {
            std::fs::create_dir_all(&app_config_dir)
                .map_err(|e| format!("Failed to create config directory: {}", e))?;
        }

        let config_path = app_config_dir.join("start_minimized.txt");
        std::fs::write(&config_path, if minimized { "true" } else { "false" })
            .map_err(|e| format!("Failed to save start_minimized config: {}", e))?;
        Ok(())
    } else {
        Err("Could not find config directory".to_string())
    }
}

// Tauri command to get startMinimized setting
#[tauri::command]
async fn get_start_minimized() -> Result<bool, String> {
    Ok(load_start_minimized_setting())
}

// Tauri command to set startMinimized setting
#[tauri::command]
async fn set_start_minimized(minimized: bool) -> Result<(), String> {
    save_start_minimized_setting(minimized)
}

// Save language setting to config file
fn save_language_setting(lang: &str) -> Result<(), String> {
    if let Some(config_dir) = dirs::config_dir() {
        let app_config_dir = config_dir.join("ivlyrics-overlay");

        if !app_config_dir.exists() {
            std::fs::create_dir_all(&app_config_dir)
                .map_err(|e| format!("Failed to create config directory: {}", e))?;
        }

        let config_path = app_config_dir.join("language.txt");
        std::fs::write(&config_path, lang)
            .map_err(|e| format!("Failed to save language config: {}", e))?;
        Ok(())
    } else {
        Err("Could not find config directory".to_string())
    }
}

// Tauri command to update language from frontend
#[tauri::command]
async fn set_tray_language(
    state: tauri::State<'_, Arc<Mutex<AppLockState>>>,
    language: String,
) -> Result<(), String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    s.language = language.clone();
    save_language_setting(&language)?;
    Ok(())
}

// Start HTTP server with custom port
async fn start_http_server<R: Runtime>(
    app_handle: AppHandle<R>,
    port: u16,
    hub: Arc<Mutex<SourceHub>>,
) {
    let window = app_handle.clone();
    let app = server::router(server::ServerState {
        hub,
        version: app_handle.package_info().version.to_string(),
        sink: Arc::new(move |update| {
            let _ = match update {
                Update::Lyrics(lyrics_data) => {
                    window.emit("lyrics-update", LyricsEvent { lyrics_data })
                }
                Update::Progress { progress, lyrics } => window.emit(
                    "progress-update",
                    ProgressEvent {
                        progress_data: progress,
                        lyrics_data: lyrics,
                    },
                ),
                Update::Switch { lyrics, progress } => window.emit(
                    "source-change",
                    SourceChangeEvent {
                        lyrics_data: lyrics,
                        progress_data: progress,
                    },
                ),
            };
        }),
    });

    let addr = format!("127.0.0.1:{}", port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect(&format!("Failed to bind to port {}", port));

    println!("HTTP server listening on http://{}", addr);

    // Emit port info to frontend
    let _ = app_handle.emit("server-port", port);

    axum::serve(listener, app)
        .await
        .expect("HTTP server failed");
}

#[tauri::command]
async fn get_latest_payloads(
    state: tauri::State<'_, Arc<Mutex<SourceHub>>>,
) -> Result<LatestPayloads, String> {
    let (lyrics_data, progress_data) = server::lock_hub(&state).shown();
    Ok(LatestPayloads {
        lyrics_data,
        progress_data,
    })
}

// Tauri command to get current server port
#[tauri::command]
async fn get_server_port(
    state: tauri::State<'_, Arc<Mutex<HttpServerPort>>>,
) -> Result<u16, String> {
    let s = state.lock().map_err(|e| e.to_string())?;
    Ok(s.port)
}

// Tauri command to set server port and save to config
#[tauri::command]
async fn set_server_port(port: u16) -> Result<(), String> {
    if port < 1024 {
        return Err("Port must be >= 1024".to_string());
    }

    // Save to config file
    if let Some(config_dir) = dirs::config_dir() {
        let app_config_dir = config_dir.join("ivlyrics-overlay");

        // Create directory if it doesn't exist
        if !app_config_dir.exists() {
            std::fs::create_dir_all(&app_config_dir)
                .map_err(|e| format!("Failed to create config directory: {}", e))?;
        }

        let config_path = app_config_dir.join("port.txt");
        std::fs::write(&config_path, port.to_string())
            .map_err(|e| format!("Failed to save port config: {}", e))?;

        Ok(())
    } else {
        Err("Could not find config directory".to_string())
    }
}

// Tauri command to restart the application
#[tauri::command]
fn restart_app(app_handle: tauri::AppHandle) {
    app_handle.restart();
    // Note: restart() does not return, so no Ok() needed
}

// Tauri command to start dragging window
#[tauri::command]
async fn start_drag(window: tauri::Window) -> Result<(), String> {
    window.start_dragging().map_err(|e| e.to_string())
}

// Tauri command to set ignore cursor events
#[tauri::command]
async fn set_ignore_cursor_events(window: tauri::Window, ignore: bool) -> Result<(), String> {
    window
        .set_ignore_cursor_events(ignore)
        .map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    if let Ok(mut s) = window.state::<Arc<Mutex<AppLockState>>>().lock() {
        s.is_interactive = !ignore;
    }
    refresh_windows_overlay_transparency(&window);
    Ok(())
}

// Tauri command to update lock state from frontend
#[tauri::command]
async fn set_lock_state(
    state: tauri::State<'_, Arc<Mutex<AppLockState>>>,
    locked: bool,
) -> Result<(), String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    s.is_locked = locked;
    Ok(())
}

// Tauri command to update unlock timing from frontend
#[tauri::command]
async fn set_unlock_timing(
    state: tauri::State<'_, Arc<Mutex<AppLockState>>>,
    wait_time: f32,
    hold_time: f32,
) -> Result<(), String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    s.unlock_wait_time = wait_time;
    s.unlock_hold_time = hold_time;
    Ok(())
}

// Tauri command to enable/disable hover unlock from frontend
#[tauri::command]
async fn set_hover_unlock_enabled(
    state: tauri::State<'_, Arc<Mutex<AppLockState>>>,
    enabled: bool,
) -> Result<(), String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    s.enable_hover_unlock = enabled;
    Ok(())
}

// Tauri command to enable/disable auto-lock from frontend
#[tauri::command]
async fn set_auto_lock_enabled(
    state: tauri::State<'_, Arc<Mutex<AppLockState>>>,
    enabled: bool,
) -> Result<(), String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    s.enable_auto_lock = enabled;
    Ok(())
}

// Tauri command to set auto-lock delay from frontend
#[tauri::command]
async fn set_auto_lock_delay(
    state: tauri::State<'_, Arc<Mutex<AppLockState>>>,
    delay: f32,
) -> Result<(), String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    s.auto_lock_delay = delay;
    Ok(())
}

#[tauri::command]
async fn open_settings_window(app: AppHandle) -> Result<(), String> {
    show_or_create_settings_window(&app)
}

// Tauri command to get system fonts
#[tauri::command]
fn get_system_fonts() -> Result<Vec<String>, String> {
    use font_kit::source::SystemSource;

    let source = SystemSource::new();
    let families = source.all_families().map_err(|e| e.to_string())?;

    let mut fonts: Vec<String> = families.into_iter().collect();
    fonts.sort();
    fonts.dedup();

    Ok(fonts)
}

// Load server port from config file or environment variable
fn load_server_port() -> u16 {
    // Try environment variable first
    if let Ok(port_str) = std::env::var("IVLYRICS_PORT") {
        if let Ok(port) = port_str.parse::<u16>() {
            if port >= 1024 {
                return port;
            }
        }
    }

    // Try config file
    if let Some(config_dir) = dirs::config_dir() {
        let config_path = config_dir.join("ivlyrics-overlay").join("port.txt");
        if let Ok(content) = std::fs::read_to_string(&config_path) {
            if let Ok(port) = content.trim().parse::<u16>() {
                if port >= 1024 {
                    return port;
                }
            }
        }
    }

    // Default port
    15000
}

fn reset_window_if_offscreen<R: Runtime>(
    window: &tauri::WebviewWindow<R>,
    fallback_x: i32,
    fallback_y: i32,
) {
    let (Ok(position), Ok(size), Ok(monitors)) = (
        window.outer_position(),
        window.outer_size(),
        window.available_monitors(),
    ) else {
        return;
    };

    let margin = 50;
    let window_left = position.x;
    let window_top = position.y;
    let window_right = position.x + size.width as i32;
    let window_bottom = position.y + size.height as i32;

    let is_visible = monitors.into_iter().any(|monitor| {
        let mon_pos = monitor.position();
        let mon_size = monitor.size();
        let mon_left = mon_pos.x - margin;
        let mon_top = mon_pos.y - margin;
        let mon_right = mon_pos.x + mon_size.width as i32 + margin;
        let mon_bottom = mon_pos.y + mon_size.height as i32 + margin;

        window_right > mon_left
            && window_left < mon_right
            && window_bottom > mon_top
            && window_top < mon_bottom
    });

    if !is_visible {
        println!(
            "Window '{}' is off-screen, resetting position to ({}, {})",
            window.label(),
            fallback_x,
            fallback_y
        );
        let _ = window.set_position(PhysicalPosition::new(fallback_x, fallback_y));
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
struct MacWindowSnapshot {
    current_x: i32,
    current_y: i32,
    current_hovering: bool,
    window_x: i32,
    window_y: i32,
}

#[cfg(target_os = "macos")]
fn run_on_main_thread_result<R, T, F>(app_handle: &AppHandle<R>, f: F) -> Result<T, String>
where
    R: Runtime + 'static,
    T: Send + 'static,
    F: FnOnce(&AppHandle<R>) -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel(1);
    let handle = app_handle.clone();
    app_handle
        .run_on_main_thread(move || {
            let _ = tx.send(f(&handle));
        })
        .map_err(|e| e.to_string())?;

    rx.recv().map_err(|e| e.to_string())?
}

#[cfg(target_os = "macos")]
fn macos_window_snapshot<R: Runtime + 'static>(
    app_handle: &AppHandle<R>,
) -> Result<Option<MacWindowSnapshot>, String> {
    #[allow(deprecated)]
    run_on_main_thread_result(app_handle, |handle| {
        use cocoa::appkit::{NSEvent, NSWindow};
        use cocoa::base::{id, nil};

        let Some(window) = handle.get_webview_window("main") else {
            return Ok(None);
        };

        let mouse_loc = unsafe { NSEvent::mouseLocation(nil) };
        let ns_window_handle = window.ns_window().map_err(|e| e.to_string())?;
        let ns_window: id = ns_window_handle as id;
        let frame = unsafe { ns_window.frame() };
        let position = window.outer_position().map_err(|e| e.to_string())?;

        Ok(Some(MacWindowSnapshot {
            current_x: mouse_loc.x as i32,
            current_y: mouse_loc.y as i32,
            current_hovering: mouse_loc.x >= frame.origin.x
                && mouse_loc.x <= (frame.origin.x + frame.size.width)
                && mouse_loc.y >= frame.origin.y
                && mouse_loc.y <= (frame.origin.y + frame.size.height),
            window_x: position.x,
            window_y: position.y,
        }))
    })
}

#[cfg(target_os = "macos")]
fn macos_set_ignore_cursor_events<R: Runtime + 'static>(
    app_handle: &AppHandle<R>,
    ignore: bool,
) -> Result<(), String> {
    run_on_main_thread_result(app_handle, move |handle| {
        if let Some(window) = handle.get_webview_window("main") {
            window
                .set_ignore_cursor_events(ignore)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })
}

#[cfg(target_os = "macos")]
fn macos_refresh_window_level<R: Runtime + 'static>(
    app_handle: &AppHandle<R>,
) -> Result<(), String> {
    #[allow(deprecated)]
    run_on_main_thread_result(app_handle, |handle| {
        use cocoa::appkit::NSWindow;
        use cocoa::base::id;

        if let Some(window) = handle.get_webview_window("main") {
            if let Ok(ns_window) = window.ns_window() {
                let ns_window = ns_window as id;
                unsafe {
                    if ns_window.level() != 25 { ns_window.setLevel_(25); }
                }
            }
        }

        Ok(())
    })
}

fn show_or_create_settings_window<R: Runtime, M: Manager<R>>(manager: &M) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = manager
            .app_handle()
            .set_activation_policy(tauri::ActivationPolicy::Regular);
    }

    if let Some(settings_window) = manager.get_webview_window("settings") {
        reset_window_if_offscreen(&settings_window, 140, 140);
        settings_window.show().map_err(|e| e.to_string())?;
        settings_window.set_focus().map_err(|e| e.to_string())?;
        settings_window
            .eval("window.location.replace('index.html?settings=true')")
            .map_err(|e| e.to_string())?;
        refresh_windows_overlay_transparency(manager);
        return Ok(());
    }

    let settings_window = tauri::WebviewWindowBuilder::new(
        manager,
        "settings",
        tauri::WebviewUrl::App("index.html?settings=true".into()),
    )
    .title("Settings")
    .inner_size(480.0, 720.0)
    .resizable(true)
    .decorations(true)
    .always_on_top(true)
    .build()
    .map_err(|e| e.to_string())?;

    reset_window_if_offscreen(&settings_window, 140, 140);
    settings_window.show().map_err(|e| e.to_string())?;
    settings_window.set_focus().map_err(|e| e.to_string())?;
    refresh_windows_overlay_transparency(manager);

    Ok(())
}

fn refresh_windows_overlay_transparency<R: Runtime, M: Manager<R>>(manager: &M) {
    #[cfg(target_os = "windows")]
    if let Some(window) = manager.get_webview_window("main") {
        let overlay = window.clone();
        // Cursor pass-through changes WS_EX_LAYERED on the window thread.
        // Queue the repair behind that change, including calls from the polling
        // thread, so the old style cannot overwrite the repaired composition.
        if let Err(error) = window.run_on_main_thread(move || {
            // WebView2 transparency only reveals the native host underneath it.
            // Tao enables DWM alpha composition only at creation. If it is lost
            // during startup or a window transition, a color reset cannot recover
            // it. Reapply the same empty blur region before repainting.
            match overlay.hwnd() {
                Ok(hwnd) => {
                    if let Err(error) = windows_transparency::install_transparency_recovery(HWND(hwnd.0 as *mut _)) {
                        eprintln!("Failed to restore Windows overlay composition: {error}");
                    }
                }
                Err(error) => eprintln!("Failed to get Windows overlay handle: {error}"),
            }
            if let Err(error) =
                overlay.set_background_color(Some(tauri::utils::config::Color(0, 0, 0, 0)))
            {
                eprintln!("Failed to refresh Windows overlay transparency: {error}");
            }
        }) {
            eprintln!("Failed to schedule Windows overlay transparency repair: {error}");
        }
    }

    #[cfg(not(target_os = "windows"))]
    let _ = manager;
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Select XWayland before Tauri initialises GTK. This must happen before any
    // window or tray is created.
    #[cfg(target_os = "linux")]
    linux_overlay::prepare_display();

    // WebView2 paints an opaque default background before the runtime API can
    // apply the transparent color. Set its one-shot default before Tauri creates
    // any webview so Windows never exposes that host-colored startup surface.
    #[cfg(target_os = "windows")]
    std::env::set_var("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "00000000");

    // Load server port
    let server_port = load_server_port();
    let start_minimized = load_start_minimized_setting();

    // Shared state for HTTP server port
    let port_state = Arc::new(Mutex::new(HttpServerPort { port: server_port }));

    let source_hub = Arc::new(Mutex::new(SourceHub::default()));
    let overlay_visibility = Arc::new(OverlayVisibility::default());

    // Load language setting
    let saved_language = load_language_setting();

    // Shared state specifically for the lock/hover logic
    let lock_state = Arc::new(Mutex::new(AppLockState {
        is_locked: true, // Default to locked (pass-through)
        is_interactive: false,
        unlock_wait_time: 1.2,            // Default: 1.2 seconds
        unlock_hold_time: 3.0,            // Default: 3 seconds
        enable_hover_unlock: true,        // Default: enabled
        enable_auto_lock: true,           // Default: enabled
        auto_lock_delay: 3.0,             // Default: 3 seconds
        language: saved_language.clone(), // Load saved language
    }));

    tauri::Builder::default()
        .on_page_load(|webview, payload| {
            // Creating a settings window is asynchronous. Repair the overlay
            // after navigation finishes as well as immediately after build().
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished)
                && matches!(webview.label(), "main" | "settings")
            {
                refresh_windows_overlay_transparency(webview);
            }
        })
        .on_window_event(|window, event| {
            if matches!(window.label(), "main" | "settings")
                && matches!(
                    event,
                    tauri::WindowEvent::Focused(_) | tauri::WindowEvent::ThemeChanged(_)
                )
            {
                refresh_windows_overlay_transparency(window);
            }
        })
        // Autostart may already have launched the overlay before the user opens it manually.
        // Keep one native overlay window and route subsequent launches to its settings window.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            let _ = show_or_create_settings_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build()) // Updater Init
        .plugin(tauri_plugin_window_state::Builder::default().build()) // Window State Persistence
        .plugin(tauri_plugin_process::init()) // Relaunch after an update
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .plugin(tauri_plugin_deep_link::init()) // Deep Link / URL Scheme
        .manage(lock_state.clone()) // Manage properly in Tauri state
        .manage(port_state.clone()) // Manage port state
        .manage(source_hub.clone()) // Retain each sender's latest payloads across frontend reloads
        .manage(overlay_visibility.clone())
        .setup(move |app| {
            // Get localized tray strings
            let tray_strings = get_tray_strings(&saved_language);

            // Setup Tray Icon with localized strings
            let quit_i = MenuItem::with_id(app, "quit", tray_strings.quit, true, None::<&str>)?;
            let settings_i = MenuItem::with_id(app, "settings", tray_strings.settings, true, None::<&str>)?;
            let reset_pos_i = MenuItem::with_id(app, "reset_pos", tray_strings.reset_pos, true, None::<&str>)?;
            let toggle_lock_i = MenuItem::with_id(app, "toggle_lock", tray_strings.toggle_lock, true, None::<&str>)?;
            let devpanel_i = MenuItem::with_id(app, "devpanel", tray_strings.devtools, true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&toggle_lock_i, &settings_i, &reset_pos_i, &devpanel_i, &quit_i])?;

            // Get tray icon - use default_window_icon with proper error handling
            let tray_icon = app.default_window_icon()
                .cloned()
                .unwrap_or_else(|| {
                    // Fallback: include icon at compile time
                    let icon_bytes = include_bytes!("../icons/32x32.png");
                    let img = image::load_from_memory(icon_bytes).expect("Failed to load embedded icon");
                    let rgba = img.to_rgba8();
                    let (width, height) = rgba.dimensions();
                    tauri::image::Image::new_owned(rgba.into_raw(), width, height)
                });


            let tray = TrayIconBuilder::with_id("main-tray")
                .icon(tray_icon)
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| {
                    match event.id.as_ref() {
                        "quit" => app.exit(0),
                        "reset_pos" => {
                             if let Some(window) = app.get_webview_window("main") {
                                 let _ = window.set_position(PhysicalPosition::new(100, 100));
                                 let _ = window.show();
                                 let _ = window.set_focus();
                             }
                        },
                        "settings" => {
                            let _ = show_or_create_settings_window(app);
                        },
                        "toggle_lock" => {
                             let state = app.state::<std::sync::Arc<std::sync::Mutex<AppLockState>>>();
                             let mut lock_state = state.lock().unwrap();
                             lock_state.is_locked = !lock_state.is_locked;
                             let new_locked = lock_state.is_locked;

                             // Emit event to frontend to update UI
                             let _ = app.emit("lock-state-update", new_locked);
                        },
                        "devpanel" => {
                            #[cfg(debug_assertions)]
                            {
                                if let Some(window) = app.get_webview_window("main") {
                                    let _ = window.eval("window.__TAURI_INTERNALS__?.invoke('plugin:devtools|open') || console.log('DevTools not available')");
                                }
                            }
                        }
                        _ => {}
                    }
                })
                .build(app);
            // The overlay can run without an AppIndicator host on Linux.
            #[cfg(target_os = "linux")]
            if let Err(error) = tray {
                eprintln!("Failed to create the tray icon: {error}");
            }
            #[cfg(not(target_os = "linux"))]
            tray?;


            // macOS Specific Configuration
            #[cfg(target_os = "macos")]
            #[allow(deprecated)]
            {
                use tauri::ActivationPolicy;
                app.set_activation_policy(if start_minimized {
                    ActivationPolicy::Accessory
                } else {
                    ActivationPolicy::Regular
                });

                use cocoa::appkit::{NSWindow, NSWindowCollectionBehavior, NSColor, NSWindowStyleMask, NSWindowTitleVisibility};
                use cocoa::base::{id, nil};

                if let Some(window) = app.get_webview_window("main") {
                    // Try to cast to NSWindow id
                    // Note: window.ns_window() returns a raw pointer/handle which we cast to id
                    if let Ok(ns_window_handle) = window.ns_window() {
                        let ns_window = ns_window_handle as id;

                        unsafe {
                            // Force Transparency
                            ns_window.setOpaque_(cocoa::base::NO);
                            ns_window.setBackgroundColor_(NSColor::clearColor(nil));
                            ns_window.setHasShadow_(cocoa::base::NO);

                            // Ensure style mask allows full size content
                            let style_mask = ns_window.styleMask() | NSWindowStyleMask::NSFullSizeContentViewWindowMask;
                            ns_window.setStyleMask_(style_mask);

                            ns_window.setTitlebarAppearsTransparent_(cocoa::base::YES);
                            ns_window.setTitleVisibility_(NSWindowTitleVisibility::NSWindowTitleHidden);

                            // Keep the overlay on every Space without participating in normal app switching.
                            let behavior = NSWindowCollectionBehavior::NSWindowCollectionBehaviorCanJoinAllSpaces |
                                           NSWindowCollectionBehavior::NSWindowCollectionBehaviorStationary |
                                           NSWindowCollectionBehavior::NSWindowCollectionBehaviorIgnoresCycle;
                            ns_window.setCollectionBehavior_(behavior);
                        }
                    } else {
                        eprintln!("Failed to acquire macOS main window handle during setup");
                    }
                }
            }

            let app_handle = app.handle().clone();

            // Check if main window is off-screen and reset position if necessary
            if let Some(window) = app.get_webview_window("main") {
                reset_window_if_offscreen(&window, 100, 100);
                #[cfg(target_os = "linux")]
                {
                    // Start click-through immediately. The frontend repeats this
                    // once the persisted lock setting is loaded.
                    let _ = window.set_ignore_cursor_events(true);
                }
            }
            refresh_windows_overlay_transparency(app);

            // Start HTTP server in background with custom port
            let app_handle_http = app_handle.clone();
            let http_port = server_port;
            let http_source_hub = source_hub.clone();
            tauri::async_runtime::spawn(async move {
                start_http_server(app_handle_http, http_port, http_source_hub).await;
            });

            // Auto-open settings window on startup (unless startMinimized is enabled)
            if !start_minimized {
                let app_handle_settings = app_handle.clone();
                // Delay slightly to ensure main window is ready
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(500));
                    let app_handle_main = app_handle_settings.clone();
                    let _ = app_handle_settings.run_on_main_thread(move || {
                        let _ = show_or_create_settings_window(&app_handle_main);
                    });
                });
            }

            {
                // The polling thread touches native window APIs directly.
                // On macOS 26 every AppKit access must stay on the main thread,
                // so the macOS path below dispatches native calls via run_on_main_thread.
                let loop_lock_state = lock_state.clone();
                let loop_app_handle = app_handle.clone();
                let loop_visibility = overlay_visibility.clone();

                std::thread::spawn(move || {
                    let mut was_hovering = false;
                    // Auto-lock must not immediately start another hover unlock
                    // while the pointer is still resting on the overlay. Re-arm
                    // only after the pointer leaves and enters again.
                    #[cfg(target_os = "linux")]
                    let mut hover_armed = true;
                    #[cfg(not(target_os = "linux"))]
                    let hover_armed = true;
                    let mut last_mouse_x = 0;
                    let mut last_mouse_y = 0;
                    let mut hover_idle = IdleTimer::default();
                    let mut last_window_x: i32 = 0;
                    let mut last_window_y: i32 = 0;
                    let mut auto_lock_idle = IdleTimer::default();
                    let mut last_topmost_refresh = Instant::now();
                    #[cfg(target_os = "windows")]
                    let mut last_foreground: isize = 0;
                    #[cfg(target_os = "windows")]
                    let mut last_fullscreen_check = Instant::now();
                    #[cfg(target_os = "linux")]
                    let linux_x11 = linux_overlay::X11State::connect();
                    #[cfg(target_os = "linux")]
                    if linux_x11.is_none() {
                        eprintln!(
                            "ivLyrics Overlay: X11 unavailable; click-through and fullscreen detection are disabled."
                        );
                    }
                    #[cfg(target_os = "linux")]
                    let mut last_active_window: Option<u32> = None;
                    #[cfg(target_os = "linux")]
                    let mut last_fullscreen_check = Instant::now();
                    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
                    let _ = &loop_visibility;
                    let mut last_poll = Instant::now();
                    let mut last_unlock_progress = 0.0;

                    loop {
                        let locked = loop_lock_state.lock().map(|s| s.is_locked).unwrap_or(true);
                        std::thread::sleep(poll_interval(locked, was_hovering));
                        let elapsed = last_poll.elapsed();
                        last_poll = Instant::now();

                        // X11 has no foreground-window callback. Poll the active window
                        // (cheap) and re-check full-screen once a second, matching the
                        // Windows backend's cadence.
                        #[cfg(target_os = "linux")]
                        {
                            let active_window = linux_x11
                                .as_ref()
                                .and_then(|x11| x11.active_window());
                            if active_window != last_active_window
                                || last_fullscreen_check.elapsed() >= Duration::from_secs(1)
                            {
                                last_active_window = active_window;
                                last_fullscreen_check = Instant::now();
                                let monitor = loop_app_handle
                                    .get_webview_window("main")
                                    .and_then(|window| {
                                        window
                                            .current_monitor()
                                            .ok()
                                            .flatten()
                                            .or_else(|| window.primary_monitor().ok().flatten())
                                    })
                                    .map(|monitor| {
                                        let position = monitor.position();
                                        let size = monitor.size();
                                        (
                                            position.x,
                                            position.y,
                                            position.x + size.width as i32,
                                            position.y + size.height as i32,
                                        )
                                    });
                                let active = match (&linux_x11, monitor) {
                                    (Some(x11), Some(monitor)) => {
                                        x11.is_fullscreen_on(monitor)
                                    }
                                    _ => false,
                                };
                                if loop_visibility
                                    .fullscreen_app
                                    .swap(active, Ordering::Relaxed)
                                    != active
                                {
                                    let _ = loop_app_handle.emit("fullscreen-app", active);
                                }
                            }
                        }

                        // Opening the Start menu or a taskbar flyout raises the taskbar over
                        // every topmost window, and it stayed above the overlay until the
                        // next two-second refresh. A change of foreground window (the menu
                        // closing, a click elsewhere) now raises the overlay again at once.
                        #[cfg(target_os = "windows")]
                        let mut raise_now = false;
                        #[cfg(target_os = "windows")]
                        {
                            let foreground = unsafe { GetForegroundWindow() }.0 as isize;
                            let foreground_changed = foreground != last_foreground;
                            if foreground_changed {
                                last_foreground = foreground;
                                raise_now = true;
                            }
                            if foreground_changed || last_fullscreen_check.elapsed() >= Duration::from_secs(1) {
                                last_fullscreen_check = Instant::now();
                                if let Some(window) = loop_app_handle.get_webview_window("main") {
                                    if let Ok(hwnd) = window.hwnd() {
                                        let active = fullscreen::foreground_is_fullscreen_near(HWND(hwnd.0 as *mut _));
                                        if loop_visibility.fullscreen_app.swap(active, Ordering::Relaxed) != active {
                                            let _ = loop_app_handle.emit("fullscreen-app", active);
                                        }
                                    }
                                }
                            }
                        }
                        #[cfg(not(target_os = "windows"))]
                        let raise_now = false;

                        // Retain periodic recovery above other topmost windows, but
                        // avoid two native writes every half second and never show a hidden window.
                        if raise_now || last_topmost_refresh.elapsed() >= Duration::from_secs(2) {
                            last_topmost_refresh = Instant::now();
                            #[cfg(target_os = "macos")]
                            let _ = macos_refresh_window_level(&loop_app_handle);

                            #[cfg(not(target_os = "macos"))]
                            if let Some(window) = loop_app_handle.get_webview_window("main") {
                                #[cfg(not(target_os = "windows"))]
                                let _ = window.set_always_on_top(true);

                                #[cfg(target_os = "windows")]
                                if !loop_visibility.hidden.load(Ordering::Relaxed) {
                                    if let Ok(hwnd) = window.hwnd() {
                                        raise_overlay_topmost(HWND(hwnd.0 as *mut _));
                                    }
                                }
                            }
                        }

                        let mut current_hovering = false;
                        let mut current_x = 0;
                        let mut current_y = 0;
                        let mut current_window_position = None;

                        #[cfg(target_os = "windows")]
                        {
                            if let Some(window) = loop_app_handle.get_webview_window("main") {
                                let mut point = POINT::default();
                                let success = unsafe { GetCursorPos(&mut point) };

                                if success.is_ok() {
                                    if let (Ok(win_pos), Ok(win_size)) =
                                        (window.outer_position(), window.inner_size())
                                    {
                                        let rel_x = point.x - win_pos.x;
                                        let rel_y = point.y - win_pos.y;

                                        current_x = point.x;
                                        current_y = point.y;
                                        current_window_position = Some((win_pos.x, win_pos.y));
                                        current_hovering = rel_x >= 0
                                            && rel_x < win_size.width as i32
                                            && rel_y >= 0
                                            && rel_y < win_size.height as i32;

                                        if let Ok(mut state) = loop_lock_state.lock() {
                                            if state.is_locked {
                                                if state.is_interactive {
                                                    let _ = window.set_ignore_cursor_events(true);
                                                    refresh_windows_overlay_transparency(&window);
                                                    state.is_interactive = false;
                                                }
                                            } else if !state.is_interactive {
                                                let _ = window.set_ignore_cursor_events(false);
                                                refresh_windows_overlay_transparency(&window);
                                                state.is_interactive = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        #[cfg(target_os = "macos")]
                        {
                            if let Ok(Some(snapshot)) = macos_window_snapshot(&loop_app_handle) {
                                current_x = snapshot.current_x;
                                current_y = snapshot.current_y;
                                current_hovering = snapshot.current_hovering;
                                current_window_position = Some((snapshot.window_x, snapshot.window_y));

                                if let Ok(mut state) = loop_lock_state.lock() {
                                    if state.is_locked {
                                        if state.is_interactive {
                                            let _ = macos_set_ignore_cursor_events(&loop_app_handle, true);
                                            state.is_interactive = false;
                                        }
                                    } else if !state.is_interactive {
                                        let _ = macos_set_ignore_cursor_events(&loop_app_handle, false);
                                        state.is_interactive = true;
                                    }
                                }
                            }
                        }

                        // XWayland exposes the global pointer and lets us toggle the
                        // window's input shape. Skip this while the overlay is hidden,
                        // so an invisible window cannot be unlocked by hovering where it
                        // used to be.
                        #[cfg(target_os = "linux")]
                        {
                            if !loop_visibility.hidden.load(Ordering::Relaxed) {
                                if let Some(x11) = &linux_x11 {
                                    if let Some((pointer_x, pointer_y)) = x11.pointer() {
                                        if let Some(window) =
                                            loop_app_handle.get_webview_window("main")
                                        {
                                            if let (Ok(win_pos), Ok(win_size)) = (
                                                window.outer_position(),
                                                window.inner_size(),
                                            ) {
                                                let rel_x = pointer_x - win_pos.x;
                                                let rel_y = pointer_y - win_pos.y;

                                                current_x = pointer_x;
                                                current_y = pointer_y;
                                                current_window_position =
                                                    Some((win_pos.x, win_pos.y));
                                                current_hovering = rel_x >= 0
                                                    && rel_x < win_size.width as i32
                                                    && rel_y >= 0
                                                    && rel_y < win_size.height as i32;
                                                let change = loop_lock_state.lock().ok().and_then(
                                                    |mut state| {
                                                        if state.is_locked && state.is_interactive {
                                                            state.is_interactive = false;
                                                            Some(true)
                                                        } else if !state.is_locked
                                                            && !state.is_interactive
                                                        {
                                                            state.is_interactive = true;
                                                            Some(false)
                                                        } else {
                                                            None
                                                        }
                                                    },
                                                );
                                                if let Some(ignore) = change {
                                                    let _ = window
                                                        .set_ignore_cursor_events(ignore);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        if current_hovering != was_hovering {
                            was_hovering = current_hovering;
                            let _ = loop_app_handle.emit("overlay-hover", current_hovering);

                            #[cfg(target_os = "linux")]
                            if current_hovering {
                                hover_armed = true;
                            }
                            if !current_hovering {
                                hover_idle.reset();
                                if last_unlock_progress != 0.0 {
                                    last_unlock_progress = 0.0;
                                    let _ = loop_app_handle.emit("unlock-progress", 0.0);
                                }
                            }
                        }

                        let (is_locked, wait_time, hold_time, hover_unlock_enabled) = loop_lock_state
                            .lock()
                            .map(|s| {
                                (
                                    s.is_locked,
                                    s.unlock_wait_time,
                                    s.unlock_hold_time,
                                    s.enable_hover_unlock,
                                )
                            })
                            .unwrap_or((true, 1.2, 3.0, true));

                        if current_hovering && hover_armed && is_locked && hover_unlock_enabled {
                            let dist_sq =
                                (current_x - last_mouse_x).pow(2) + (current_y - last_mouse_y).pow(2);

                            hover_idle.observe(dist_sq < 25, elapsed);

                            last_mouse_x = current_x;
                            last_mouse_y = current_y;

                            let progress = hover_idle.progress(wait_time, hold_time);
                            if progress != last_unlock_progress {
                                last_unlock_progress = progress;
                                let _ = loop_app_handle.emit("unlock-progress", progress);
                            }

                            if hover_idle.seconds() >= wait_time + hold_time {
                                if let Ok(mut state) = loop_lock_state.lock() {
                                    state.is_locked = false;
                                    let _ = loop_app_handle.emit("lock-state-update", false);
                                    hover_idle.reset();
                                }
                            }
                        } else {
                            hover_idle.reset();
                            if last_unlock_progress != 0.0 {
                                last_unlock_progress = 0.0;
                                let _ = loop_app_handle.emit("unlock-progress", 0.0);
                            }
                            last_mouse_x = current_x;
                            last_mouse_y = current_y;
                        }

                        let (is_locked_now, enable_auto_lock, auto_lock_delay) = loop_lock_state
                            .lock()
                            .map(|s| (s.is_locked, s.enable_auto_lock, s.auto_lock_delay))
                            .unwrap_or((true, true, 3.0));

                        if let Some((current_win_x, current_win_y)) = current_window_position {
                            if !is_locked_now && enable_auto_lock {
                                auto_lock_idle.observe(
                                    current_win_x == last_window_x && current_win_y == last_window_y,
                                    elapsed,
                                );
                                if auto_lock_idle.seconds() >= auto_lock_delay {
                                    if let Ok(mut state) = loop_lock_state.lock() {
                                        state.is_locked = true;
                                        let _ = loop_app_handle.emit("lock-state-update", true);
                                    }
                                    #[cfg(target_os = "linux")]
                                    if current_hovering {
                                        hover_armed = false;
                                    }
                                    auto_lock_idle.reset();
                                }
                            } else {
                                auto_lock_idle.reset();
                            }
                            last_window_x = current_win_x;
                            last_window_y = current_win_y;
                        } else {
                            auto_lock_idle.reset();
                        }
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            start_drag,
            open_settings_window,
            set_ignore_cursor_events,
            set_lock_state,
            set_unlock_timing,
            set_hover_unlock_enabled,
            set_auto_lock_enabled,
            set_auto_lock_delay,
            get_system_fonts,
            get_latest_payloads,
            get_server_port,
            set_server_port,
            restart_app,
            set_tray_language,
            get_start_minimized,
            set_start_minimized,
            set_overlay_hidden,
            get_fullscreen_app_active
        ])

        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::{LyricsData, ProgressData};

    #[test]
    fn accepts_track_aware_payloads() {
        let lyrics: LyricsData = serde_json::from_value(serde_json::json!({
            "trackUri": "spotify:track:new",
            "track": {
                "title": "New song",
                "artist": "Artist",
                "album": "Album",
                "duration": 180000
            },
            "lyrics": [{
                "startTime": 1000,
                "endTime": 2000,
                "text": "Hello",
                "syllables": [
                    { "startTime": 1000, "endTime": 1500, "text": "Hel" },
                    { "startTime": 1500, "endTime": 2000, "text": "lo" }
                ],
                "vocals": {
                    "lead": {
                        "id": "lead",
                        "role": "lead",
                        "speakerColor": "#00d4ff",
                        "syllables": [
                            { "startTime": 1000, "endTime": 1500, "text": "Hel" },
                            { "startTime": 1500, "endTime": 2000, "text": "lo" }
                        ]
                    },
                    "background": [{
                        "id": "backing",
                        "role": "background",
                        "speakerColor": "#ff7ab6",
                        "syllables": [
                            { "startTime": 1250, "endTime": 1900, "text": "Hey" }
                        ]
                    }]
                }
            }],
            "isSynced": true
        }))
        .expect("track-aware lyrics payload should deserialize");
        let progress: ProgressData = serde_json::from_value(serde_json::json!({
            "trackUri": "spotify:track:new",
            "position": 1000,
            "isPlaying": true
        }))
        .expect("track-aware progress payload should deserialize");

        assert_eq!(lyrics.track_uri.as_deref(), Some("spotify:track:new"));
        assert_eq!(lyrics.lyrics[0].syllables.len(), 2);
        assert_eq!(lyrics.lyrics[0].syllables[1].text, "lo");
        let vocals = lyrics.lyrics[0]
            .vocals
            .as_ref()
            .expect("multi-vocal payload should deserialize");
        assert_eq!(vocals.lead.syllables.len(), 2);
        assert_eq!(vocals.background.len(), 1);
        assert_eq!(
            vocals.background[0].speaker_color.as_deref(),
            Some("#ff7ab6")
        );
        assert_eq!(progress.track_uri.as_deref(), Some("spotify:track:new"));
    }

    #[test]
    fn keeps_legacy_payloads_compatible() {
        let lyrics: LyricsData = serde_json::from_value(serde_json::json!({
            "track": {
                "title": "Legacy song",
                "artist": "Artist",
                "album": "Album",
                "duration": 180000
            },
            "lyrics": [],
            "isSynced": true
        }))
        .expect("legacy lyrics payload should deserialize");
        let progress: ProgressData = serde_json::from_value(serde_json::json!({
            "position": 1000,
            "isPlaying": true
        }))
        .expect("legacy progress payload should deserialize");

        assert_eq!(lyrics.track_uri, None);
        assert!(lyrics.lyrics.is_empty());
        assert_eq!(progress.track_uri, None);
    }
}
