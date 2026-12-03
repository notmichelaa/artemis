//! ARTEMIS desktop shell (Phase R2): Tauri v2 commands + real-time events around `artemis-core`.
//!
//! Events emitted to the UI:
//!   downloads        Vec<JobSnapshot>   ~3x/s while anything is active (and once after each state change)
//!   dl-event         engine::Event      status / completed / failed
//!   library-changed  ()                 reload the game list
//!   game-metadata-updated Game           update one game's metadata without reloading the grid
//!   cover-updated    {id, path, ...}    a cover finished downloading
//!   game-started     {id, elapsed}      a game was launched (elapsed = seconds, 0 on launch)
//!   game-stopped     {id, seconds}      a game exited; `seconds` = length of that session
//!   game-added       {id, title}        a finished download was auto-imported as a game
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(windows)]
use std::process::Command;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    #[link_name = "GetDiskFreeSpaceExW"]
    fn get_disk_free_space_ex_w(
        directory_name: *const u16,
        free_bytes_available: *mut u64,
        total_number_of_bytes: *mut u64,
        total_number_of_free_bytes: *mut u64,
    ) -> i32;
    #[link_name = "GetDriveTypeW"]
    fn get_drive_type_w(root_path_name: *const u16) -> u32;
}

use artemis_core::engine::{
    join_phrases, AddOptions, ArchiveFate, DownloadManager, Event, ExtractorInfo, ExtractorPref,
    JobSnapshot, ManagerConfig,
};
use artemis_core::library::{self, Game, Library, PendingInstall, PlaySession, ScanResult};
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::{broadcast::error::RecvError, Semaphore};
use tokio::task::JoinSet;
#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::SetProcessWorkingSetSizeEx;
#[cfg(windows)]
use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_SET_QUOTA,
};

struct AppState {
    dm: DownloadManager,
    lib: Library,
    covers: PathBuf,
    default_dir: PathBuf,
    /// Games whose automatic hero/logo lookups were attempted this session.
    no_hero: Mutex<HashSet<String>>,
    /// Why Ctrl+Alt+A could not be registered (another app owns it), shown in Settings.
    hotkey_error: Mutex<Option<String>>,
    /// Currently running games: game id -> session start. One entry per game, so no duplicate launches.
    running: Mutex<HashMap<String, Instant>>,
    /// Games undergoing install-folder changes cannot be launched or modified concurrently.
    uninstalling: Mutex<HashSet<String>>,
}

type Res<T> = Result<T, String>;

fn err<E: std::fmt::Display>(x: E) -> String {
    format!("{x:#}")
}

fn tick(app: &AppHandle, dm: &DownloadManager) {
    let _ = app.emit("downloads", dm.jobs());
}

#[cfg(windows)]
fn trim_app_memory() {
    struct ProcessInfo {
        id: u32,
        parent_id: u32,
        name: String,
    }

    fn trim_process(process_id: u32, current_process_id: u32) {
        let process = unsafe {
            if process_id == current_process_id {
                GetCurrentProcess()
            } else {
                OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_SET_QUOTA, 0, process_id)
            }
        };
        if process.is_null() {
            return;
        }
        unsafe {
            let _ = K32EmptyWorkingSet(process);
            let _ = SetProcessWorkingSetSizeEx(process, usize::MAX, usize::MAX, 0);
            if process_id != current_process_id {
                let _ = CloseHandle(process);
            }
        }
    }

    let current_process_id = unsafe { GetCurrentProcessId() };
    trim_process(current_process_id, current_process_id);

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return;
    }
    let mut processes = Vec::new();
    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while has_entry {
        let name_len = entry.szExeFile.iter().position(|&unit| unit == 0).unwrap_or(entry.szExeFile.len());
        processes.push(ProcessInfo {
            id: entry.th32ProcessID,
            parent_id: entry.th32ParentProcessID,
            name: String::from_utf16_lossy(&entry.szExeFile[..name_len]),
        });
        has_entry = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    unsafe {
        let _ = CloseHandle(snapshot);
    }

    let mut descendants = HashSet::from([current_process_id]);
    let mut webview_processes = HashSet::new();
    loop {
        let previous_count = descendants.len();
        for process in &processes {
            if descendants.contains(&process.parent_id) && descendants.insert(process.id) {
                if process.name.eq_ignore_ascii_case("msedgewebview2.exe") {
                    webview_processes.insert(process.id);
                }
            }
        }
        if descendants.len() == previous_count {
            break;
        }
    }
    for process_id in webview_processes {
        trim_process(process_id, current_process_id);
    }
}

#[cfg(not(windows))]
fn trim_app_memory() {}

fn request_memory_trim() {
    let _ = tauri::async_runtime::spawn_blocking(trim_app_memory);
}

// --------------------------------------------------------------------------- //
// Settings (stored in the library file's `ui` map)
// --------------------------------------------------------------------------- //
fn yes() -> bool {
    true
}

fn default_theme() -> String {
    "midnight-amber".to_string()
}

fn default_download_completion_action() -> String {
    "nothing".to_string()
}

fn default_ui_style() -> String {
    "modern".to_string()
}

fn valid_theme(theme: &str) -> bool {
    matches!(
        theme,
        "midnight-amber" | "steam-slate" | "cyberpunk-neon" | "oled-pitch-black"
    )
}

fn valid_download_completion_action(action: &str) -> bool {
    matches!(action, "nothing" | "notify" | "sleep" | "shutdown")
}

fn valid_ui_style(style: &str) -> bool {
    matches!(style, "modern" | "classic")
}

fn valid_accent(color: &str) -> bool {
    let bytes = color.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

#[derive(Deserialize)]
struct Settings {
    speed_limit_mbps: f64,
    max_concurrent: usize,
    download_dir: String,
    /// "auto" | "winrar" | "sevenzip"
    #[serde(default)]
    extractor: String,
    /// Delete the archive after a CLEAN extraction (exit code 0). Default off.
    #[serde(default)]
    delete_archive: bool,
    /// Import extracted games into the library automatically. Default on.
    #[serde(default = "yes")]
    auto_import: bool,
    /// Hide to system tray instead of exiting when closing the main window. Default off.
    #[serde(default)]
    minimize_to_tray: bool,
    /// Show a Windows notification when a download or extraction finishes. Default on.
    #[serde(default = "yes")]
    notify_on_complete: bool,
    /// Poster card width in pixels (130..230).
    #[serde(default)]
    card_size: Option<u64>,
    /// Launch a game directly when double-clicking its poster card. Default off.
    #[serde(default)]
    quick_launch_dblclick: bool,
    /// Optional SteamGridDB API v2 key for vertical 600x900 poster fallback. Blank by default.
    #[serde(default)]
    steamgriddb_api_key: String,
    /// Show the "Continue Playing" shelf at the top of the Library. Default on.
    #[serde(default = "yes")]
    show_continue_playing: bool,
    /// Appearance theme preset. Defaults to the signature warm dark theme.
    #[serde(default = "default_theme")]
    theme: String,
    /// Optional custom six-digit hex accent color.
    #[serde(default)]
    accent_color: String,
    /// Ambient poster hover glow. Default on.
    #[serde(default = "yes")]
    ambient_poster_glow: bool,
    /// UI presentation style. Defaults to Modern Glass.
    #[serde(default = "default_ui_style")]
    ui_style: String,
    /// One-shot action after a successful download queue completes.
    #[serde(default = "default_download_completion_action")]
    download_completion_action: String,
    /// Global Ctrl+Alt+A summon / hide hotkey. Default on.
    #[serde(default = "yes")]
    global_hotkey: bool,
}

fn settings_from_ui(ui: &serde_json::Map<String, Value>, default_dir: &Path) -> Settings {
    Settings {
        speed_limit_mbps: ui.get("speed_limit_mbps").and_then(Value::as_f64).unwrap_or(0.0),
        max_concurrent: ui.get("max_concurrent").and_then(Value::as_u64).unwrap_or(1) as usize,
        extractor: ui.get("extractor").and_then(Value::as_str).unwrap_or("auto").to_string(),
        delete_archive: ui.get("delete_archive").and_then(Value::as_bool).unwrap_or(false),
        auto_import: ui.get("auto_import").and_then(Value::as_bool).unwrap_or(true),
        minimize_to_tray: ui.get("minimize_to_tray").and_then(Value::as_bool).unwrap_or(false),
        notify_on_complete: ui.get("notify_on_complete").and_then(Value::as_bool).unwrap_or(true),
        card_size: Some(ui.get("card_size").and_then(Value::as_u64).unwrap_or(170).clamp(130, 230)),
        quick_launch_dblclick: ui.get("quick_launch_dblclick").and_then(Value::as_bool).unwrap_or(false),
        show_continue_playing: ui.get("show_continue_playing").and_then(Value::as_bool).unwrap_or(true),
        theme: ui
            .get("theme")
            .and_then(Value::as_str)
            .filter(|theme| valid_theme(theme))
            .unwrap_or("midnight-amber")
            .to_string(),
        accent_color: ui
            .get("accent_color")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|color| valid_accent(color))
            .unwrap_or("")
            .to_string(),
        ambient_poster_glow: ui.get("ambient_poster_glow").and_then(Value::as_bool).unwrap_or(true),
        ui_style: ui
            .get("ui_style")
            .and_then(Value::as_str)
            .filter(|style| valid_ui_style(style))
            .unwrap_or("modern")
            .to_string(),
        download_completion_action: ui
            .get("download_completion_action")
            .and_then(Value::as_str)
            .filter(|action| valid_download_completion_action(action))
            .unwrap_or("nothing")
            .to_string(),
        global_hotkey: ui.get("global_hotkey").and_then(Value::as_bool).unwrap_or(true),
        steamgriddb_api_key: ui
            .get("steamgriddb_api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string(),
        download_dir: ui
            .get("download_dir")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| default_dir.to_string_lossy().into_owned()),
    }
}

fn ui_bool(lib: &Library, key: &str, default: bool) -> bool {
    lib.ui().get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn ui_str(lib: &Library, key: &str) -> String {
    lib.ui()
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

#[tauri::command]
fn get_settings(s: State<'_, AppState>) -> Value {
    let st = settings_from_ui(&s.lib.ui(), &s.default_dir);
    json!({
        "speed_limit_mbps": st.speed_limit_mbps,
        "max_concurrent": st.max_concurrent,
        "download_dir": st.download_dir,
        "extractor": ExtractorPref::parse(&st.extractor).as_str(),
        // detected once at startup: { winrar, sevenzip, preference, selected, fell_back }
        "extractors": s.dm.extractor_info(),
        "delete_archive": st.delete_archive,
        "auto_import": st.auto_import,
        "minimize_to_tray": st.minimize_to_tray,
        "notify_on_complete": st.notify_on_complete,
        "card_size": st.card_size.unwrap_or(170),
        "quick_launch_dblclick": st.quick_launch_dblclick,
        "show_continue_playing": st.show_continue_playing,
        "theme": st.theme,
        "accent_color": st.accent_color,
        "ambient_poster_glow": st.ambient_poster_glow,
        "ui_style": st.ui_style,
        "download_completion_action": st.download_completion_action,
        "global_hotkey": st.global_hotkey,
        "hotkey_error": s.hotkey_error.lock().ok().and_then(|g| g.clone()),
        "steamgriddb_api_key": st.steamgriddb_api_key,
    })
}

#[tauri::command]
async fn check_for_app_update(app: AppHandle) -> Res<String> {
    use tauri_plugin_updater::UpdaterExt;

    let update = app.updater().map_err(err)?.check().await.map_err(err)?;
    if let Some(update) = update {
        update
            .download_and_install(|_, _| {}, || {})
            .await
            .map_err(err)?;
        app.restart();
    }
    Ok("Artemis is up to date.".to_string())
}

#[tauri::command]
fn save_settings(app: AppHandle, s: State<'_, AppState>, v: Settings) -> Res<()> {
    let mbps = v.speed_limit_mbps.max(0.0);
    let conc = v.max_concurrent.clamp(1, 10);
    s.dm.set_speed_limit((mbps * 1_000_000.0) as u64);
    s.dm.set_max_concurrent(conc);
    s.dm.set_default_dir(v.download_dir.clone());
    let pref = ExtractorPref::parse(&v.extractor);
    s.dm.set_extractor_pref(pref);
    s.lib.set_ui("extractor", json!(pref.as_str()));
    s.lib.set_ui("delete_archive", json!(v.delete_archive));
    s.lib.set_ui("auto_import", json!(v.auto_import));
    s.lib.set_ui("minimize_to_tray", json!(v.minimize_to_tray));
    s.lib.set_ui("notify_on_complete", json!(v.notify_on_complete));
    s.lib.set_ui("quick_launch_dblclick", json!(v.quick_launch_dblclick));
    s.lib.set_ui("show_continue_playing", json!(v.show_continue_playing));
    let theme = if valid_theme(&v.theme) { v.theme.as_str() } else { "midnight-amber" };
    let accent_color = v.accent_color.trim();
    s.lib.set_ui("theme", json!(theme));
    s.lib.set_ui("accent_color", json!(if valid_accent(accent_color) { accent_color } else { "" }));
    s.lib.set_ui("ambient_poster_glow", json!(v.ambient_poster_glow));
    let ui_style = if valid_ui_style(&v.ui_style) { v.ui_style.as_str() } else { "modern" };
    s.lib.set_ui("ui_style", json!(ui_style));
    let download_completion_action = if valid_download_completion_action(&v.download_completion_action) {
        v.download_completion_action.as_str()
    } else {
        "nothing"
    };
    s.lib.set_ui("download_completion_action", json!(download_completion_action));
    s.lib.set_ui("global_hotkey", json!(v.global_hotkey));
    s.lib.set_ui("steamgriddb_api_key", json!(v.steamgriddb_api_key.trim()));
    if let Some(sz) = v.card_size {
        s.lib.set_ui("card_size", json!(sz.clamp(130, 230)));
    }
    s.lib.set_ui("speed_limit_mbps", json!(mbps));
    s.lib.set_ui("max_concurrent", json!(conc));
    s.lib.set_ui("download_dir", json!(v.download_dir));
    s.lib.save().map_err(err)?;
    // everything is saved; now (un)register Ctrl+Alt+A. A clash with another app is reported, not fatal.
    apply_summon_hotkey(&app, v.global_hotkey).map_err(|e| format!("Settings saved, but {e}"))
}

/// Re-scan for WinRAR / 7-Zip (the user may have installed one while Artemis was open).
#[tauri::command]
fn refresh_extractors(s: State<'_, AppState>) -> ExtractorInfo {
    s.dm.refresh_extractors()
}

// --------------------------------------------------------------------------- //
// Library commands
// --------------------------------------------------------------------------- //
#[tauri::command]
async fn get_games(s: State<'_, AppState>) -> Res<Vec<GameWithStatus>> {
    let games = s.lib.games();
    tauri::async_runtime::spawn_blocking(move || {
        games
            .into_iter()
            .map(|game| GameWithStatus {
                missing_files: game.has_missing_files(),
                game,
            })
            .collect()
    })
    .await
    .map_err(err)
}

#[derive(serde::Serialize)]
struct GameWithStatus {
    #[serde(flatten)]
    game: Game,
    missing_files: bool,
}

#[tauri::command]
fn save_game_notes(s: State<'_, AppState>, id: String, notes: Option<String>) -> Res<()> {
    s.lib.set_notes(&id, notes).map_err(err)
}

#[tauri::command]
fn get_play_sessions(s: State<'_, AppState>) -> Vec<PlaySession> {
    s.lib.play_sessions()
}

#[tauri::command]
fn add_game(s: State<'_, AppState>, title: String, install_dir: String, exe_path: String) -> Res<Game> {
    let g = s.lib.add_game(title.trim(), &install_dir, &exe_path, None, true).map_err(err)?;
    detect_into(&s.lib, &g.id);
    let _ = s.lib.save();
    Ok(s.lib.get(&g.id).unwrap_or(g))
}

#[tauri::command]
fn edit_game(
    s: State<'_, AppState>,
    id: String,
    title: String,
    exe_path: String,
    install_dir: String,
    collections: Vec<String>,
    // None = leave the saved arguments alone; Some("") clears them
    launch_args: Option<String>,
    // None = leave alone; Some("") clears (the next version check re-detects it)
    installed_build: Option<String>,
    installed_build_date: Option<String>,
) -> Res<Game> {
    let operations = s.uninstalling.lock().unwrap_or_else(|e| e.into_inner());
    if operations.contains(&id) {
        return Err("This game is undergoing a folder operation.".into());
    }
    let resolved_dir = library::resolve_install_dir(&install_dir, &exe_path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let g = s
        .lib
        .update(&id, |g| {
            g.title = title.trim().to_string();
            g.exe_path = exe_path;
            g.install_dir = resolved_dir;
            g.collections = collections;
            if let Some(a) = launch_args {
                let a = a.trim().to_string();
                g.launch_args = (!a.is_empty()).then_some(a);
            }
            if let Some(b) = installed_build {
                let b = b.trim().to_string();
                g.installed_build = (!b.is_empty()).then_some(b);
            }
            if let Some(d) = installed_build_date {
                let d = d.trim().to_string();
                g.installed_build_date = (!d.is_empty()).then_some(d);
            }
        })
        .ok_or("game not found")?;
    s.lib.save().map_err(err)?;
    Ok(g)
}

#[tauri::command]
fn toggle_favorite(s: State<'_, AppState>, id: String) -> Res<bool> {
    let g = s.lib.update(&id, |g| g.favorite = !g.favorite).ok_or("game not found")?;
    s.lib.save().map_err(err)?;
    Ok(g.favorite)
}

/// Removes the library entry and its cover; game files on disk are never touched.
#[tauri::command]
fn remove_game(s: State<'_, AppState>, id: String) -> Res<()> {
    let operations = s.uninstalling.lock().unwrap_or_else(|e| e.into_inner());
    if operations.contains(&id) {
        return Err("This game is undergoing a folder operation.".into());
    }
    if let Some(g) = s.lib.get(&id) {
        for p in [&g.cover_path, &g.hero_path, &g.logo_path] {
            if !p.is_empty() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    s.lib.remove(&id).map_err(err)
}

#[tauri::command]
fn launch_game(app: AppHandle, s: State<'_, AppState>, id: String) -> Res<()> {
    let g = s.lib.get(&id).ok_or("game not found")?;
    let exe = PathBuf::from(&g.exe_path);
    if g.exe_path.is_empty() || !exe.is_file() {
        return Err("No valid .exe is set for this game. Open Edit and pick one.".into());
    }
    // One instance per game: claim the slot BEFORE spawning, so a double-click can't start two.
    let started = Instant::now();
    let started_at = library::now_secs();
    {
        let uninstalling = s.uninstalling.lock().unwrap_or_else(|e| e.into_inner());
        if uninstalling.contains(&id) {
            return Err(format!("{} is undergoing a folder operation", g.title));
        }
        let mut run = s.running.lock().unwrap_or_else(|e| e.into_inner());
        if run.contains_key(&id) {
            return Err(format!("{} is already running", g.title));
        }
        run.insert(id.clone(), started);
    }
    // quote-aware split: -windowed "-profile=My Profile"  ->  ["-windowed", "-profile=My Profile"]
    let args = g.launch_args.as_deref().map(library::split_launch_args).unwrap_or_default();
    let mut child = match std::process::Command::new(&exe)
        .args(&args)
        .current_dir(exe.parent().unwrap_or(Path::new(".")))
        .spawn()
    {
        Ok(c) => c,
        Err(x) => {
            s.running.lock().unwrap_or_else(|e| e.into_inner()).remove(&id); // release the slot
            return Err(format!("Could not start the game: {x}"));
        }
    };
    s.lib.update(&id, |g| g.last_played = library::now_secs());
    let _ = s.lib.save();
    let _ = app.emit("game-started", json!({ "id": id, "elapsed": 0 }));
    let _ = app.emit("library-changed", ());
    request_memory_trim();
    tauri::async_runtime::spawn(async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        request_memory_trim();
    });

    let lib = s.lib.clone();
    let title = g.title;
    std::thread::spawn(move || {
        let _ = child.wait();
        let secs = started.elapsed().as_secs_f64();
        if let Err(e) = lib.record_play_session(PlaySession {
            game_id: id.clone(),
            game_title: title,
            started_at,
            duration_seconds: secs,
        }) {
            eprintln!("artemis: could not save completed play session for {id}: {e}");
        }
        // free the slot first, so get_running_games is already correct when the UI hears about it
        app.state::<AppState>().running.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        let _ = app.emit("game-stopped", json!({ "id": id, "seconds": secs as u64 }));
        let _ = app.emit("library-changed", ()); // total playtime changed
    });
    Ok(())
}

// --------------------------------------------------------------------------- //
// Version status (installed build vs. newest build named by Steam)
// --------------------------------------------------------------------------- //
/// Fill a game's installed build / date from its folder names + the exe's date, only where they
/// are still empty (cheap: no process is spawned, so it is fine for bulk imports). Does not save.
fn detect_into(lib: &Library, id: &str) {
    let Some(g) = lib.get(id) else { return };
    if g.installed_build.is_some() && g.installed_build_date.is_some() {
        return;
    }
    let info = library::detect_build_light(&g.install_dir, &g.exe_path);
    lib.update(id, |g| {
        if g.installed_build.is_none() {
            g.installed_build = info.build.clone();
        }
        if g.installed_build_date.is_none() {
            g.installed_build_date = info.date.clone();
        }
    });
}

/// The exe's `ProductVersion` (File properties > Details), via PowerShell. Generic values such as
/// 0.0.0.0 / 1.0.0.0 are ignored. Windows only; blocking.
fn exe_product_version(exe: &Path) -> Option<String> {
    if !cfg!(windows) || !exe.is_file() {
        return None;
    }
    let ps = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let mut cmd = std::process::Command::new(ps);
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        "[System.Diagnostics.FileVersionInfo]::GetVersionInfo($env:ARTEMIS_EXE).ProductVersion",
    ])
    .env("ARTEMIS_EXE", exe); // path travels in the environment, never in the script text
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    library::normalize_product_version(&String::from_utf8_lossy(&out.stdout))
}

/// Folder / archive name first, then the exe's ProductVersion; date = the exe's last-modified day.
fn detect_build_deep(install_dir: &str, exe_path: &str) -> library::BuildInfo {
    let mut info = library::detect_build_light(install_dir, exe_path);
    if info.build.is_none() && !exe_path.trim().is_empty() {
        info.build = exe_product_version(Path::new(exe_path.trim()));
    }
    info
}

/// Edit section "Detect" button: works on the (possibly unsaved) exe / folder fields.
#[tauri::command]
async fn detect_build_info(exe_path: String, install_dir: String) -> Res<library::BuildInfo> {
    tauri::async_runtime::spawn_blocking(move || detect_build_deep(&install_dir, &exe_path)).await.map_err(err)
}

// ---- SteamCMD public-branch build (the same data SteamDB shows) ------------------------ //
// BEGIN-PURE-STEAMCMD
/// Public-branch build of an app according to SteamCMD's web API.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SteamCmdBuild {
    buildid: String,
    /// `timeupdated` as `1 December 2026`.
    date: Option<String>,
}

/// SteamCMD sends numbers as strings (`"buildid":"123"`); accept both.
fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// `data.<appid>.depots.branches.public.{buildid, timeupdated}`.
fn parse_steamcmd_public(v: &Value, appid: u64) -> Option<SteamCmdBuild> {
    let branch = v
        .get("data")?
        .get(appid.to_string())?
        .get("depots")?
        .get("branches")?
        .get("public")?;
    let buildid = json_u64(branch.get("buildid")?)?;
    let date = branch
        .get("timeupdated")
        .and_then(json_u64)
        .filter(|&t| t > 0)
        .map(|t| library::format_long_date(t as i64));
    Some(SteamCmdBuild { buildid: buildid.to_string(), date })
}

/// An installed build that starts with `v` (`v2.12`) or is dotted (`2.12`) is a version number.
fn wants_version(installed: Option<&str>) -> bool {
    installed.map(str::trim).is_some_and(|i| i.starts_with(['v', 'V']) || i.contains('.'))
}

/// Version-style install + a `vX.Y` version in Steam News -> that version (News date).
/// Otherwise the exact SteamCMD public `buildid` + `timeupdated`; News (build-id style) only when
/// SteamCMD had nothing. -> (latest_build, latest_build_date)
fn pick_latest(
    installed: Option<&str>,
    news: Option<&library::LatestBuild>,
    cmd: Option<&SteamCmdBuild>,
) -> Option<(String, Option<String>)> {
    if wants_version(installed) {
        if let Some(n) = news.filter(|n| n.build.contains('.')) {
            return Some((n.build.clone(), n.date.clone()));
        }
    }
    if let Some(c) = cmd {
        return Some((c.buildid.clone(), c.date.clone()));
    }
    news.map(|n| (n.build.clone(), n.date.clone()))
}
// END-PURE-STEAMCMD

/// Work out the newest public build of a Steam game and store it as `latest_build` (+ date), then
/// stamp `last_version_check`. Two sources, asked at the same time:
///  * SteamCMD (`api.steamcmd.net/v1/info/<appid>`): the exact public-branch `buildid` + `timeupdated`
///  * Steam News (`ISteamNews/GetNewsForApp`): a `vX.Y` version named in an official announcement
/// A version-style installed build (`v2.12`) is compared against News' version when there is one;
/// everything else gets the exact build id. Also fills in a missing installed build.
#[tauri::command]
async fn check_game_version_status(app: AppHandle, s: State<'_, AppState>, game_id: String) -> Res<Game> {
    let g = s.lib.get(&game_id).ok_or("game not found")?;
    let client = library::http_client();
    let mut appid = g.steam_appid;
    if appid == 0 {
        match library::find_steam_app(&client, &g.title).await {
            (Some((hit, _)), _) => appid = hit.id,
            (None, Some(e)) => return Err(format!("Steam search failed: {e}")),
            (None, None) => {
                return Err("No matching Steam store page found for this title. Pick one under Cover art > Steam search.".into())
            }
        }
    }
    let detected = if g.installed_build.is_none() || g.installed_build_date.is_none() {
        let (dir, exe) = (g.install_dir.clone(), g.exe_path.clone());
        tauri::async_runtime::spawn_blocking(move || detect_build_deep(&dir, &exe)).await.map_err(err)?
    } else {
        library::BuildInfo::default()
    };
    let installed_now = g.installed_build.clone().or_else(|| detected.build.clone());
    // both lookups at once; one of them failing is fine as long as the other answers
    let steamcmd = async {
        let resp = client
            .get(format!("https://api.steamcmd.net/v1/info/{appid}"))
            .send()
            .await
            .map_err(|e| format!("SteamCMD request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("SteamCMD returned HTTP {}", resp.status().as_u16()));
        }
        let v: Value = resp.json().await.map_err(|e| format!("SteamCMD answer was unreadable: {e}"))?;
        Ok::<Option<SteamCmdBuild>, String>(parse_steamcmd_public(&v, appid))
    };
    let (news, cmd) = tokio::join!(library::fetch_latest_build(&client, appid), steamcmd);
    if let (Err(a), Err(b)) = (&news, &cmd) {
        return Err(format!("Could not check Steam: {b}; {a}"));
    }
    let latest = pick_latest(
        installed_now.as_deref(),
        news.as_ref().ok().and_then(Option::as_ref),
        cmd.as_ref().ok().and_then(Option::as_ref),
    );
    let app_changed = g.steam_appid != appid;
    let updated = s
        .lib
        .update(&game_id, |g| {
            if g.steam_appid == 0 {
                g.steam_appid = appid;
            }
            if g.installed_build.is_none() {
                g.installed_build = detected.build.clone();
            }
            if g.installed_build_date.is_none() {
                g.installed_build_date = detected.date.clone();
            }
            if let Some((build, date)) = &latest {
                g.latest_build = Some(build.clone());
                g.latest_build_date = date.clone();
            }
            g.last_version_check = Some(library::format_long_date(library::now_secs() as i64));
        })
        .ok_or("game not found")?;
    s.lib.save().map_err(err)?;
    if app_changed {
        if let Ok(mut attempted) = s.no_hero.lock() {
            attempted.remove(&game_id);
        }
    }
    let _ = app.emit("game-metadata-updated", updated.clone());
    Ok(updated)
}

/// Open a Steam / SteamDB page in the default browser (nothing else is allowed through).
#[tauri::command]
fn open_url(url: String) -> Res<()> {
    if url.starts_with("https://steamdb.info/") || url.starts_with("https://store.steampowered.com/") {
        open_path(url, false)
    } else {
        Err("That link is not allowed.".into())
    }
}

#[tauri::command]
fn exit_app(app: AppHandle) {
    app.exit(0);
}

/// `game_id -> seconds since it was launched` for every game that is running right now.
#[tauri::command]
fn get_running_games(s: State<'_, AppState>) -> HashMap<String, u64> {
    s.running
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(id, t)| (id.clone(), t.elapsed().as_secs()))
        .collect()
}

/// Windows-safe file name for a shortcut (`Fate/Grand Order: X` -> `Fate Grand Order X`).
fn safe_file_name(title: &str) -> String {
    let spaced: String = title
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || (c as u32) < 0x20 { ' ' } else { c })
        .collect();
    let joined = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut name: String = joined.trim_matches(|c| c == ' ' || c == '.').chars().take(100).collect();
    name = name.trim_matches(|c| c == ' ' || c == '.').to_string();
    if name.is_empty() {
        return "Game".into();
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.ends_with(|c: char| c.is_ascii_digit()));
    if reserved {
        name.push('_');
    }
    name
}

/// Write `<lnk>` with PowerShell + WScript.Shell. Values travel in environment variables, never in the
/// script text, so quotes or `$` in a title / path / argument string can't break (or inject into) it.
fn make_shortcut(lnk: &Path, exe: &Path, args: Option<&str>) -> Res<()> {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let _ = std::fs::remove_file(lnk); // start clean: no stale hotkey / window-style from an old shortcut
    let script = "$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:ARTEMIS_LNK); \
        $s.TargetPath = $env:ARTEMIS_EXE; $s.WorkingDirectory = $env:ARTEMIS_DIR; \
        $s.IconLocation = $env:ARTEMIS_EXE + ',0'; \
        if ($env:ARTEMIS_ARGS) { $s.Arguments = $env:ARTEMIS_ARGS }; $s.Save()";
    let ps = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let mut cmd = std::process::Command::new(ps);
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script])
        .env("ARTEMIS_LNK", lnk)
        .env("ARTEMIS_EXE", exe)
        .env("ARTEMIS_DIR", dir)
        .env_remove("ARTEMIS_ARGS");
    if let Some(a) = args.map(str::trim).filter(|a| !a.is_empty()) {
        cmd.env("ARTEMIS_ARGS", a);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().map_err(|e| format!("Could not run PowerShell: {e}"))?;
    if !out.status.success() || !lnk.is_file() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if msg.is_empty() { "PowerShell could not create the shortcut.".into() } else { format!("Could not create the shortcut: {msg}") });
    }
    Ok(())
}

/// `<Desktop>\<Game Title>.lnk` -> the game's .exe (working dir = the exe's folder, Arguments = the
/// saved launch arguments, icon = the exe's own). Returns the path of the shortcut.
#[tauri::command]
async fn create_desktop_shortcut(app: AppHandle, s: State<'_, AppState>, game_id: String) -> Res<String> {
    if !cfg!(windows) {
        return Err("Desktop shortcuts are only supported on Windows.".into());
    }
    let g = s.lib.get(&game_id).ok_or("game not found")?;
    let exe = PathBuf::from(&g.exe_path);
    if g.exe_path.is_empty() || !exe.is_file() {
        return Err("No valid .exe is set for this game. Open Edit and pick one.".into());
    }
    // the real Desktop (also right when it is redirected to OneDrive), else %USERPROFILE%\Desktop
    let desktop = app
        .path()
        .desktop_dir()
        .ok()
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Desktop")))
        .ok_or("could not find the Desktop folder")?;
    let lnk = desktop.join(format!("{}.lnk", safe_file_name(&g.title)));
    let args = g.launch_args.clone();
    let out = lnk.clone();
    tauri::async_runtime::spawn_blocking(move || make_shortcut(&out, &exe, args.as_deref()))
        .await
        .map_err(err)??;
    Ok(lnk.to_string_lossy().into_owned())
}

#[tauri::command]
fn open_path(path: String, reveal: bool) -> Res<()> {
    let (prog, args): (&str, Vec<String>) = if cfg!(windows) {
        ("explorer", vec![if reveal { format!("/select,{path}") } else { path }])
    } else if cfg!(target_os = "macos") {
        ("open", vec![path])
    } else {
        ("xdg-open", vec![path])
    };
    std::process::Command::new(prog).args(args).spawn().map(|_| ()).map_err(err)
}

#[tauri::command]
fn clean_name(raw: String) -> String {
    library::clean_title(&raw)
}

#[tauri::command]
async fn detect_exe(folder: String) -> Res<Option<String>> {
    tauri::async_runtime::spawn_blocking(move || {
        let hint = Path::new(&folder).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        library::find_primary_exe(Path::new(&folder), &hint, 3).map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .map_err(err)
}

#[tauri::command]
async fn scan_folder(s: State<'_, AppState>, parent: String) -> Res<Vec<ScanResult>> {
    let known = s.lib.known_dirs();
    tauri::async_runtime::spawn_blocking(move || library::scan_parent_folder(Path::new(&parent), &known))
        .await
        .map_err(err)
}

#[derive(Deserialize)]
struct Import {
    title: String,
    folder: String,
    exe: Option<String>,
}

#[tauri::command]
fn import_games(s: State<'_, AppState>, items: Vec<Import>) -> Res<usize> {
    for i in &items {
        let g = s
            .lib
            .add_game(&i.title, &i.folder, i.exe.as_deref().unwrap_or(""), None, false)
            .map_err(err)?;
        detect_into(&s.lib, &g.id);
    }
    s.lib.save().map_err(err)?;
    Ok(items.len())
}

// --------------------------------------------------------------------------- //
// Covers
// --------------------------------------------------------------------------- //
async fn cover_job(app: AppHandle, lib: Library, dir: PathBuf, id: String, save: bool) -> Option<Value> {
    let g = lib.get(&id)?;
    let sgdb_key = ui_str(&lib, "steamgriddb_api_key");
    let client = library::http_client();
    let r = library::fetch_cover(&client, &g.title, &dir, &id, Some(sgdb_key.as_str())).await;
    let ps = r.path.as_ref().map(|p| p.to_string_lossy().into_owned());
    let appid = r.matched.as_ref().map(|m| m.id);
    // matched a Steam page -> also pull its store info (description, developer, genres, ...)
    let meta = match appid {
        Some(a) => library::fetch_steam_metadata(&client, a).await,
        None => None,
    };
    let appid_changed = appid.map(|a| g.steam_appid != a).unwrap_or(false);
    let updated_game = if ps.is_some() || appid.is_some() {
        let updated = lib.update(&id, |g| {
            if let Some(a) = appid {
                if g.steam_appid != a {
                    if !g.hero_custom {
                        g.hero_path.clear();
                    }
                    g.logo_path.clear();
                    g.clear_store_meta();
                }
                g.steam_appid = a;
                if let Some(m) = meta {
                    m.apply_to(g);
                }
            }
            if let Some(p) = ps {
                g.cover_path = p;
                g.cover_custom = false;
            }
        });
        if save {
            let _ = lib.save();
        }
        updated
    } else {
        None
    };
    if appid_changed {
        if let Ok(mut attempted) = app.state::<AppState>().no_hero.lock() {
            attempted.remove(&id);
        }
    }
    if appid.is_some() {
        if let Some(game) = updated_game {
            let _ = app.emit("game-metadata-updated", game);
        }
    }
    let out = json!({
        "id": id, "path": r.path, "source": r.source,
        "matched": r.matched.as_ref().map(|m| &m.name).or(r.sgdb_name.as_ref()),
        "score": r.score, "error": r.error,
    });
    let _ = app.emit("cover-updated", out.clone());
    Some(out)
}

#[tauri::command]
async fn refetch_cover(app: AppHandle, s: State<'_, AppState>, id: String) -> Res<Value> {
    let (lib, dir) = (s.lib.clone(), s.covers.clone());
    cover_job(app, lib, dir, id, true).await.ok_or_else(|| "game not found".to_string())
}

/// Background: fetch covers for every game that has none (4 at a time). Returns how many queued.
#[tauri::command]
fn fetch_missing_covers(app: AppHandle, s: State<'_, AppState>) -> usize {
    let todo: Vec<String> = s
        .lib
        .games()
        .into_iter()
        .filter(|g| g.cover_path.is_empty() && !g.cover_custom)
        .map(|g| g.id)
        .collect();
    let n = todo.len();
    if n == 0 {
        return 0;
    }
    let (lib, dir) = (s.lib.clone(), s.covers.clone());
    tauri::async_runtime::spawn(async move {
        let sem = Arc::new(Semaphore::new(4));
        let mut set = JoinSet::new();
        for id in todo {
            let (app, lib, dir, sem) = (app.clone(), lib.clone(), dir.clone(), sem.clone());
            set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                cover_job(app, lib, dir, id, false).await;
            });
        }
        while set.join_next().await.is_some() {}
        let _ = lib.save();
    });
    n
}

/// Install artwork the user picked. Marked custom so bulk re-fetches never overwrite it; `appid`
/// (Steam picks) also resets the cached hero backdrop.
fn apply_cover(lib: &Library, id: &str, path: &Path, appid: Option<u64>, meta: Option<library::SteamMeta>) -> Res<Game> {
    let ps = path.to_string_lossy().into_owned();
    let g = lib
        .update(id, |g| {
            g.cover_path = ps;
            g.cover_custom = true;
            if let Some(a) = appid {
                if g.steam_appid != a {
                    if !g.hero_custom {
                        g.hero_path.clear();
                    }
                    g.logo_path.clear();
                    g.clear_store_meta();
                }
                g.steam_appid = a;
                if let Some(m) = meta {
                    m.apply_to(g);
                }
            }
        })
        .ok_or("game not found")?;
    lib.save().map_err(err)?;
    Ok(g)
}

/// (c) Browse a local .png / .jpg / .webp: copied into the covers cache.
#[tauri::command]
fn set_custom_cover(s: State<'_, AppState>, id: String, src: String) -> Res<Game> {
    let p = library::import_custom_cover(Path::new(&src), &s.covers, &id).map_err(err)?;
    apply_cover(&s.lib, &id, &p, None, None)
}

#[tauri::command]
fn set_custom_hero(s: State<'_, AppState>, id: String, src: String) -> Res<Game> {
    if s.lib.get(&id).is_none() {
        return Err("game not found".into());
    }
    let filename = format!("{id}_custom");
    let path = library::import_custom_cover(Path::new(&src), &s.covers.join("heroes"), &filename).map_err(err)?;
    let path = path.to_string_lossy().into_owned();
    let game = s
        .lib
        .update(&id, |g| {
            g.hero_path = path;
            g.hero_custom = true;
        })
        .ok_or("game not found")?;
    s.lib.save().map_err(err)?;
    if let Ok(mut attempted) = s.no_hero.lock() {
        attempted.remove(&id);
    }
    Ok(game)
}

/// (b) Paste an image URL: downloaded into the covers cache.
#[tauri::command]
async fn set_cover_url(s: State<'_, AppState>, id: String, url: String) -> Res<Game> {
    if s.lib.get(&id).is_none() {
        return Err("game not found".into());
    }
    let p = library::download_custom_cover(&library::http_client(), &url, &s.covers, &id).await.map_err(err)?;
    apply_cover(&s.lib, &id, &p, None, None)
}

/// (a) Custom Steam search: the UI lists these and the user picks one.
#[tauri::command]
async fn search_steam(query: String) -> Res<Vec<library::SteamItem>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = library::steam_search(&library::http_client(), q).await.map_err(err)?;
    items.truncate(8);
    Ok(items)
}

#[tauri::command]
async fn apply_steam_cover(s: State<'_, AppState>, id: String, appid: u64, name: String) -> Res<Game> {
    if s.lib.get(&id).is_none() {
        return Err("game not found".into());
    }
    let item = library::SteamItem { id: appid, name };
    let sgdb_key = ui_str(&s.lib, "steamgriddb_api_key");
    let r = library::fetch_cover_for_app(
        &library::http_client(),
        item,
        1.0,
        &s.covers,
        &id,
        Some(sgdb_key.as_str()),
    )
    .await;
    let Some(p) = r.path else {
        return Err(r.error.unwrap_or_else(|| "that Steam app has no artwork".into()));
    };
    if let Ok(mut m) = s.no_hero.lock() {
        m.remove(&id);
    }
    // the user picked this store page: take its metadata too
    let meta = library::fetch_steam_metadata(&library::http_client(), appid).await;
    apply_cover(&s.lib, &id, &p, Some(appid), meta)
}

/// Pull (or re-pull) Steam store info for one game: description, developer, publisher, release
/// date and genres. Uses the saved Steam app id, or finds the store page from the title first.
#[tauri::command]
async fn refresh_game_metadata(app: AppHandle, s: State<'_, AppState>, game_id: String) -> Res<Game> {
    let g = s.lib.get(&game_id).ok_or("game not found")?;
    let client = library::http_client();
    let mut appid = g.steam_appid;
    if appid == 0 {
        match library::find_steam_app(&client, &g.title).await {
            (Some((hit, _)), _) => appid = hit.id,
            (None, Some(e)) => return Err(format!("Steam search failed: {e}")),
            (None, None) => {
                return Err("No matching Steam store page found for this title. Pick one under Cover art > Steam search.".into())
            }
        }
    }
    let meta = library::fetch_steam_metadata(&client, appid)
        .await
        .ok_or("Steam has no public store information for this app")?;
    let app_changed = g.steam_appid != appid;
    let updated = s
        .lib
        .update(&game_id, |g| {
            if g.steam_appid != appid {
                if !g.hero_custom {
                    g.hero_path.clear();
                }
                g.logo_path.clear();
                g.clear_store_meta();
                g.steam_appid = appid;
            }
            meta.apply_to(g);
        })
        .ok_or("game not found")?;
    s.lib.save().map_err(err)?;
    if app_changed {
        if let Ok(mut attempted) = s.no_hero.lock() {
            attempted.remove(&game_id);
        }
    }
    let _ = app.emit("game-metadata-updated", updated.clone());
    Ok(updated)
}

#[derive(serde::Serialize)]
struct HeroAssets {
    hero_path: Option<String>,
    logo_path: Option<String>,
    steam_appid: u64,
}

async fn load_game_hero_assets(s: &AppState, id: &str) -> Res<HeroAssets> {
    let g = s.lib.get(&id).ok_or("game not found")?;
    let mut hero_path = (!g.hero_path.is_empty() && Path::new(&g.hero_path).is_file()).then(|| g.hero_path.clone());
    let mut logo_path = (!g.logo_path.is_empty() && Path::new(&g.logo_path).is_file()).then(|| g.logo_path.clone());
    let attempted = s.no_hero.lock().map_err(err)?.contains(id);
    if attempted || (hero_path.is_some() && logo_path.is_some()) {
        return Ok(HeroAssets { hero_path, logo_path, steam_appid: g.steam_appid });
    }

    let client = library::http_client();
    let mut appid = g.steam_appid;
    if appid == 0 {
        if let (Some((hit, _)), _) = library::find_steam_app(&client, &g.title).await {
            appid = hit.id;
        }
    }
    if appid == 0 {
        s.no_hero.lock().map_err(err)?.insert(id.to_string());
        return Ok(HeroAssets { hero_path, logo_path, steam_appid: 0 });
    }

    let sgdb_key = ui_str(&s.lib, "steamgriddb_api_key");
    if hero_path.is_none() && !g.hero_custom {
        hero_path = library::fetch_hero_with_fallbacks(
            &client,
            appid,
            &s.covers,
            id,
            &g.title,
            Some(&sgdb_key),
        )
        .await
        .map(|path| path.to_string_lossy().into_owned());
    }
    if logo_path.is_none() {
        logo_path = library::fetch_hero_logo(&client, appid, &s.covers, id)
            .await
            .map(|path| path.to_string_lossy().into_owned());
    }

    let updated = s.lib.update(id, |game| {
        game.steam_appid = appid;
        if !game.hero_custom {
            if let Some(path) = &hero_path {
                game.hero_path = path.clone();
            }
        }
        if let Some(path) = &logo_path {
            game.logo_path = path.clone();
        }
    }).ok_or("game not found")?;
    s.lib.save().map_err(err)?;
    s.no_hero.lock().map_err(err)?.insert(id.to_string());
    Ok(HeroAssets {
        hero_path: if updated.hero_path.is_empty() { None } else { Some(updated.hero_path) },
        logo_path: if updated.logo_path.is_empty() { None } else { Some(updated.logo_path) },
        steam_appid: appid,
    })
}

/// Widescreen hero and transparent logo for a game's details view.
#[tauri::command]
async fn fetch_game_hero_assets(s: State<'_, AppState>, id: String) -> Res<HeroAssets> {
    load_game_hero_assets(&s, &id).await
}

/// Backward-compatible hero-only command.
#[tauri::command]
async fn ensure_hero(s: State<'_, AppState>, id: String) -> Res<Option<String>> {
    Ok(load_game_hero_assets(&s, &id).await?.hero_path)
}

fn game_install_dir(g: &Game) -> Option<PathBuf> {
    library::resolve_install_dir(&g.install_dir, &g.exe_path)
}

#[derive(serde::Serialize, Clone)]
struct InstallMoveProgress {
    game_id: String,
    phase: String,
    copied_bytes: u64,
    total_bytes: u64,
    copied_files: usize,
    total_files: usize,
    percent: u8,
}

fn emit_install_move_progress(
    app: &AppHandle,
    game_id: &str,
    phase: &str,
    copied_bytes: u64,
    total_bytes: u64,
    copied_files: usize,
    total_files: usize,
) {
    let percent = if phase == "complete" {
        100
    } else if total_bytes > 0 {
        ((copied_bytes as f64 / total_bytes as f64) * 100.0).floor().clamp(0.0, 100.0) as u8
    } else if total_files > 0 {
    ((copied_files as f64 / total_files as f64) * 100.0).floor().clamp(0.0, 100.0) as u8
    } else {
        0
    };
    let _ = app.emit(
        "install-move-progress",
        InstallMoveProgress {
            game_id: game_id.to_string(),
            phase: phase.to_string(),
            copied_bytes,
            total_bytes,
            copied_files,
            total_files,
            percent,
        },
    );
}

fn install_tree_metrics(root: &Path) -> Res<(u64, usize)> {
    let metadata = std::fs::symlink_metadata(root).map_err(err)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("The install folder must be a regular directory, not a symbolic link.".into());
    }
    let mut total_bytes = 0u64;
    let mut total_files = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).map_err(err)? {
            let entry = entry.map_err(err)?;
            let metadata = std::fs::symlink_metadata(entry.path()).map_err(err)?;
            if metadata.file_type().is_symlink() {
                return Err("The install folder contains a symbolic link; move it manually to avoid copying files outside the folder.".into());
            }
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() {
                total_files = total_files.checked_add(1).ok_or("Too many files in install folder.")?;
                total_bytes = total_bytes.checked_add(metadata.len()).ok_or("Install folder size is too large.")?;
            } else {
                return Err("The install folder contains an unsupported filesystem entry.".into());
            }
        }
    }
    Ok((total_bytes, total_files))
}

fn copy_install_tree(
    app: &AppHandle,
    game_id: &str,
    source: &Path,
    destination: &Path,
    total_bytes: u64,
    total_files: usize,
) -> Res<()> {
    fn copy_dir(
        app: &AppHandle,
        game_id: &str,
        source: &Path,
        destination: &Path,
        copied_bytes: &mut u64,
        copied_files: &mut usize,
        total_bytes: u64,
        total_files: usize,
    ) -> Res<()> {
        std::fs::create_dir_all(destination).map_err(err)?;
        for entry in std::fs::read_dir(source).map_err(err)? {
            let entry = entry.map_err(err)?;
            let from = entry.path();
            let to = destination.join(entry.file_name());
            let metadata = std::fs::symlink_metadata(&from).map_err(err)?;
            if metadata.file_type().is_symlink() {
                return Err("The install folder changed and now contains a symbolic link.".into());
            }
            if metadata.is_dir() {
                copy_dir(app, game_id, &from, &to, copied_bytes, copied_files, total_bytes, total_files)?;
            } else if metadata.is_file() {
                let mut input = std::fs::File::open(&from).map_err(err)?;
                let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(&to).map_err(err)?;
                let mut buffer = vec![0u8; 1024 * 1024];
                loop {
                    let read = input.read(&mut buffer).map_err(err)?;
                    if read == 0 {
                        break;
                    }
                    output.write_all(&buffer[..read]).map_err(err)?;
                    *copied_bytes = copied_bytes.saturating_add(read as u64);
                    emit_install_move_progress(
                        app,
                        game_id,
                        "copying",
                        *copied_bytes,
                        total_bytes,
                        *copied_files,
                        total_files,
                    );
                }
                output.flush().map_err(err)?;
                std::fs::set_permissions(&to, metadata.permissions()).map_err(err)?;
                *copied_files = copied_files.saturating_add(1);
                emit_install_move_progress(app, game_id, "copying", *copied_bytes, total_bytes, *copied_files, total_files);
            } else {
                return Err("The install folder changed and contains an unsupported filesystem entry.".into());
            }
        }
        Ok(())
    }

    let mut copied_bytes = 0;
    let mut copied_files = 0;
    std::fs::create_dir(destination).map_err(err)?;
    let result = copy_dir(
        app,
        game_id,
        source,
        destination,
        &mut copied_bytes,
        &mut copied_files,
        total_bytes,
        total_files,
    );
    if let Err(error) = result {
        return match std::fs::remove_dir_all(destination) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(format!("{error}; the incomplete destination could not be removed: {cleanup}")),
        };
    }
    Ok(())
}

fn remove_incomplete_install_copy(destination: &Path, message: String) -> String {
    match std::fs::remove_dir_all(destination) {
        Ok(()) => message,
        Err(error) => format!("{message}; the incomplete destination could not be removed: {error}"),
    }
}

fn protected_install_dirs(s: &AppState, excluded_game_id: &str) -> Vec<PathBuf> {
    let mut protected = vec![s.default_dir.clone()];
    if let Some(app_data) = s.covers.parent() {
        protected.push(app_data.to_path_buf());
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        protected.push(PathBuf::from(profile));
    }
    for game in s.lib.games().into_iter().filter(|game| game.id != excluded_game_id) {
        if let Some(dir) = game_install_dir(&game) {
            protected.push(dir);
        }
    }
    protected
}

#[tauri::command]
async fn locate_game_folder(app: AppHandle, s: State<'_, AppState>, game_id: String, folder: String) -> Res<Game> {
    {
        let mut operations = s.uninstalling.lock().unwrap_or_else(|e| e.into_inner());
        if !operations.insert(game_id.clone()) {
            return Err("This game already has a folder operation in progress.".into());
        }
    }
    let result = async {
        if s.running.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&game_id) {
            return Err("Stop the game before relocating its install folder.".into());
        }
        let game = s.lib.get(&game_id).ok_or("game not found")?;
        let (install_dir, exe_path) = tauri::async_runtime::spawn_blocking(move || {
            let dir = std::fs::canonicalize(&folder).map_err(err)?;
            if !dir.is_dir() {
                return Err("Choose a folder that contains the game files.".into());
            }
            let exe = library::find_primary_exe(&dir, &game.title, 5)
                .ok_or("No game executable was found in the selected folder.")?;
            Ok::<(String, String), String>((
                dir.to_string_lossy().into_owned(),
                exe.to_string_lossy().into_owned(),
            ))
        })
        .await
        .map_err(err)??;
        let updated = s.lib.set_install_location(&game_id, &install_dir, &exe_path).map_err(err)?;
        let _ = app.emit("library-changed", ());
        Ok(updated)
    }
    .await;
    s.uninstalling.lock().unwrap_or_else(|e| e.into_inner()).remove(&game_id);
    result
}

#[tauri::command]
async fn move_game_install_dir(
    app: AppHandle,
    s: State<'_, AppState>,
    game_id: String,
    new_parent_dir: String,
) -> Res<Game> {
    {
        let mut operations = s.uninstalling.lock().unwrap_or_else(|e| e.into_inner());
        if !operations.insert(game_id.clone()) {
            return Err("This game already has a folder operation in progress.".into());
        }
    }
    let result = async {
        if s.running.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&game_id) {
            return Err("Stop the game before moving its install folder.".into());
        }
        let game = s.lib.get(&game_id).ok_or("game not found")?;
        let source_path = game_install_dir(&game).ok_or("No install folder is recorded for this game.")?;
        let source_exe = PathBuf::from(&game.exe_path);
        let protected = protected_install_dirs(&s, &game_id);
        let id_for_copy = game_id.clone();
        let app_for_copy = app.clone();
        let (source, destination, destination_exe) = tauri::async_runtime::spawn_blocking(move || {
            let source = safe_uninstall_dir(&source_path, &protected)?;
            let source_exe = std::fs::canonicalize(&source_exe)
                .map_err(|e| format!("The recorded executable is unavailable: {e}"))?;
            let relative_exe = source_exe
                .strip_prefix(&source)
                .map_err(|_| "The recorded executable is outside the install folder.".to_string())?
                .to_path_buf();
            let parent = std::fs::canonicalize(&new_parent_dir)
                .map_err(|e| format!("Cannot access the destination folder: {e}"))?;
            if !parent.is_dir() {
                return Err("Choose an existing destination folder.".into());
            }
            let name = source.file_name().ok_or("The install folder has no usable name.")?;
            let destination = parent.join(name);
            if destination.exists() {
                return Err("A folder with that name already exists at the destination.".into());
            }
            let source_key = library::norm_path(&source);
            let destination_key = library::norm_path(&destination);
            if same_or_ancestor_path(&source_key, &destination_key)
                || same_or_ancestor_path(&destination_key, &source_key)
            {
                return Err("The destination must not be inside or above the current install folder.".into());
            }
            let (total_bytes, total_files) = install_tree_metrics(&source)?;
            let available = windows_free_bytes(&parent)
                .ok_or("Could not check free space on the destination drive.")?;
            if available < total_bytes {
                return Err(format!(
                    "Not enough free space: {} is required, but only {} is available.",
                    total_bytes, available
                ));
            }
            emit_install_move_progress(&app_for_copy, &id_for_copy, "copying", 0, total_bytes, 0, total_files);
            if let Err(error) = copy_install_tree(
                &app_for_copy,
                &id_for_copy,
                &source,
                &destination,
                total_bytes,
                total_files,
            ) {
                return Err(error);
            }
            let copied = match install_tree_metrics(&destination) {
                Ok(metrics) => metrics,
                Err(error) => return Err(remove_incomplete_install_copy(&destination, error)),
            };
            if copied != (total_bytes, total_files) {
                return Err(remove_incomplete_install_copy(&destination, format!(
                    "Destination verification failed: expected {total_files} files / {total_bytes} bytes, found {} files / {} bytes.",
                    copied.1, copied.0
                )));
            }
            let destination_exe = destination.join(relative_exe);
            if !destination_exe.is_file() {
                return Err(remove_incomplete_install_copy(
                    &destination,
                    "The copied game executable could not be verified.".into(),
                ));
            }
            emit_install_move_progress(
                &app_for_copy,
                &id_for_copy,
                "updating",
                total_bytes,
                total_bytes,
                total_files,
                total_files,
            );
            Ok::<(PathBuf, PathBuf, PathBuf), String>((source, destination, destination_exe))
        })
        .await
        .map_err(err)??;
        let destination_text = destination.to_string_lossy().into_owned();
        let exe_text = destination_exe.to_string_lossy().into_owned();
        let updated = match s.lib.set_install_location(&game_id, &destination_text, &exe_text) {
            Ok(game) => game,
            Err(error) => {
                let cleanup = tauri::async_runtime::spawn_blocking(move || std::fs::remove_dir_all(&destination).map_err(err))
                    .await
                    .map_err(err)?;
                return Err(match cleanup {
                    Ok(()) => format!("The library could not be updated; the original folder was kept: {error}"),
                    Err(cleanup_error) => format!(
                        "The library could not be updated ({error}), and the copied folder could not be removed ({cleanup_error})."
                    ),
                });
            }
        };
        let _ = app.emit("library-changed", ());
        let old_path_for_delete = source.clone();
        let protected = protected_install_dirs(&s, &game_id);
        let deleted = tauri::async_runtime::spawn_blocking(move || {
            let safe_source = safe_uninstall_dir(&old_path_for_delete, &protected)?;
            std::fs::remove_dir_all(safe_source).map_err(err)
        })
        .await
        .map_err(err)?;
        if let Err(error) = deleted {
            return Err(format!(
                "The game was moved and the library was updated, but the old folder could not be removed: {error}"
            ));
        }
        emit_install_move_progress(&app, &game_id, "complete", 0, 0, 0, 0);
        Ok(updated)
    }
    .await;
    s.uninstalling.lock().unwrap_or_else(|e| e.into_inner()).remove(&game_id);
    result
}

/// Total bytes of the install folder (None when no folder is known / it no longer exists).
#[tauri::command]
async fn get_install_size(s: State<'_, AppState>, id: String) -> Res<Option<u64>> {
    let g = s.lib.get(&id).ok_or("game not found")?;
    let Some(dir) = game_install_dir(&g) else {
        return Ok(None);
    };
    tauri::async_runtime::spawn_blocking(move || dir.is_dir().then(|| library::dir_size(&dir)))
        .await
        .map_err(err)
}

#[derive(serde::Serialize)]
struct LibraryDiskUsage {
    total_bytes: u64,
    counted_games: usize,
    games: Vec<GameDiskUsage>,
}

#[derive(serde::Serialize)]
struct GameDiskUsage {
    id: String,
    title: String,
    install_dir: String,
    install_size_bytes: Option<u64>,
}

/// Total bytes used on disk across all games with an existing install folder.
#[tauri::command]
async fn get_library_disk_usage(s: State<'_, AppState>) -> Res<LibraryDiskUsage> {
    let games = s.lib.games();
    tauri::async_runtime::spawn_blocking(move || {
        let mut sizes = HashMap::new();
        let mut total_bytes = 0u64;
        let mut counted_games = 0usize;
        let mut entries = Vec::with_capacity(games.len());
        for g in games {
            let dir = game_install_dir(&g);
            let install_dir = dir
                .as_ref()
                .map(|d| std::path::absolute(d).unwrap_or_else(|_| d.clone()).to_string_lossy().into_owned())
                .unwrap_or_else(|| g.install_dir.clone());
            let install_size_bytes = dir.filter(|d| d.is_dir()).map(|dir| {
                counted_games += 1;
                let key = library::norm_path(&dir);
                if let Some(size) = sizes.get(&key) {
                    *size
                } else {
                    let size = library::dir_size(&dir);
                    total_bytes += size;
                    sizes.insert(key, size);
                    size
                }
            });
            entries.push(GameDiskUsage { id: g.id, title: g.title, install_dir, install_size_bytes });
        }
        LibraryDiskUsage {
            total_bytes,
            counted_games,
            games: entries,
        }
    })
    .await
    .map_err(err)
}

fn same_or_ancestor_path(parent: &str, child: &str) -> bool {
    child == parent
        || child.strip_prefix(parent)
            .map(|rest| rest.starts_with('\\') || rest.starts_with('/'))
            .unwrap_or(false)
}

fn safe_uninstall_dir(dir: &Path, protected_dirs: &[PathBuf]) -> Res<PathBuf> {
    let metadata = std::fs::symlink_metadata(dir).map_err(err)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("The install path is not a regular directory.".into());
    }
    let absolute = std::path::absolute(dir).map_err(err)?;
    let mut current = PathBuf::new();
    for component in absolute.components() {
        if matches!(component, std::path::Component::ParentDir) {
            return Err("The install path contains an unsafe parent-directory segment.".into());
        }
        current.push(component.as_os_str());
        if !matches!(component, std::path::Component::Prefix(_)) {
            let metadata = std::fs::symlink_metadata(&current).map_err(err)?;
            if metadata.file_type().is_symlink() {
                return Err("For safety, Artemis will not delete through a symbolic link.".into());
            }
        }
    }
    let canonical = std::fs::canonicalize(dir).map_err(err)?;
    let normal_components = canonical
        .components()
        .filter(|part| matches!(part, std::path::Component::Normal(_)))
        .count();
    if normal_components < 2 {
        return Err("For safety, Artemis will not delete a drive root or top-level folder.".into());
    }
    let canonical_key = library::norm_path(&canonical);
    for protected in protected_dirs {
        let protected = std::fs::canonicalize(protected)
            .unwrap_or_else(|_| std::path::absolute(protected).unwrap_or_else(|_| protected.clone()));
        if same_or_ancestor_path(&canonical_key, &library::norm_path(&protected)) {
            return Err("For safety, Artemis will not delete a protected application, download, or user folder.".into());
        }
    }
    if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        let profile = std::fs::canonicalize(&profile).unwrap_or(profile);
        if same_or_ancestor_path(&canonical_key, &library::norm_path(&profile)) {
            return Err("For safety, Artemis will not delete your user profile folder.".into());
        }
    }
    Ok(canonical)
}

#[tauri::command]
async fn uninstall_game_files(app: AppHandle, s: State<'_, AppState>, game_id: String) -> Res<Game> {
    {
        let mut uninstalling = s.uninstalling.lock().unwrap_or_else(|e| e.into_inner());
        if !uninstalling.insert(game_id.clone()) {
            return Err("This game is already being uninstalled.".into());
        }
    }
    let result = async {
        if s.running.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&game_id) {
            return Err("Stop the game before uninstalling its files.".into());
        }
        let game = s.lib.get(&game_id).ok_or("game not found")?;
        let dir = game_install_dir(&game).ok_or("No install folder is recorded for this game.")?;
        let mut protected_dirs = vec![s.default_dir.clone()];
        if let Some(app_data) = s.covers.parent() {
            protected_dirs.push(app_data.to_path_buf());
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            protected_dirs.push(PathBuf::from(profile));
        }
        for other in s.lib.games().into_iter().filter(|other| other.id != game_id) {
            if let Some(other_dir) = game_install_dir(&other) {
                protected_dirs.push(other_dir);
            }
        }
        tauri::async_runtime::spawn_blocking(move || {
            let dir = safe_uninstall_dir(&dir, &protected_dirs)?;
            std::fs::remove_dir_all(&dir).map_err(err)?;
            Ok::<PathBuf, String>(dir)
        })
        .await
        .map_err(err)??;
        let updated = s
            .lib
            .update(&game_id, |g| {
                g.install_dir.clear();
                g.exe_path.clear();
                g.installed_build = None;
                g.installed_build_date = None;
            })
            .ok_or("game not found")?;
        s.lib.save().map_err(|e| format!("Files were deleted, but the library update could not be saved: {e}"))?;
        let _ = app.emit("library-changed", ());
        Ok(updated)
    }.await;
    s.uninstalling.lock().unwrap_or_else(|e| e.into_inner()).remove(&game_id);
    result
}

// --------------------------------------------------------------------------- //
// Downloads
// --------------------------------------------------------------------------- //
#[derive(Deserialize)]
struct DlReq {
    url: String,
    title: Option<String>,
    #[serde(default)]
    install: bool,
    #[serde(default)]
    extract: bool,
    connections: Option<usize>,
    directory: Option<String>,
    headers: Option<HashMap<String, String>>,
}

#[tauri::command]
fn add_download(app: AppHandle, s: State<'_, AppState>, req: DlReq) -> Res<String> {
    let url = req.url.trim().to_string();
    // Same URL already queued / running / paused / failed? Say so BEFORE touching pending installs.
    if let Some(status) = s.dm.active_job_status_for_url(&url) {
        return Err(format!("That URL is already in your downloads ({}).", status.label()));
    }
    // Blank title -> the engine detects the game name from the download's real file name.
    let custom_title = req.title.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(String::from);
    let mut opts = AddOptions::default();
    opts.title = custom_title.clone();
    opts.game_folder = true; // <base downloads dir>\<Game Title>\ (with (2), (3) ... on clashes)
    opts.connections = req.connections.unwrap_or(8).clamp(1, 32);
    opts.extract = req.extract;
    opts.output = req.directory.filter(|d| !d.trim().is_empty()).map(PathBuf::from);
    opts.headers = req.headers.unwrap_or_default();
    // delete the archive only when asked to (Settings) AND the engine confirms a clean extraction
    opts.delete_archive = req.extract && ui_bool(&s.lib, "delete_archive", false);

    if req.install {
        let title = custom_title.clone().unwrap_or_default(); // empty -> detected title / folder name later
        s.lib.set_pending(&url, PendingInstall { id: library::new_id(), title }).map_err(err)?;
    }
    match s.dm.add(&url, opts) {
        Ok(id) => {
            tick(&app, &s.dm);
            Ok(id)
        }
        Err(e) => {
            s.lib.pop_pending(&url);
            Err(err(e))
        }
    }
}

#[derive(serde::Serialize)]
struct ProbeInfo {
    /// Clean game title (what the Game title field is filled with).
    title: String,
    /// Real archive file name found in the headers / redirect.
    filename: String,
    /// Safe subfolder name for that title, for the "Save to" preview.
    folder: String,
    /// Server-reported download size, when available.
    content_length_bytes: Option<u64>,
    drive_root: Option<String>,
    free_bytes: Option<u64>,
    best_drive_root: Option<String>,
    best_drive_free_bytes: Option<u64>,
}

#[derive(serde::Serialize)]
struct DriveSpaceInfo {
    drive_root: Option<String>,
    free_bytes: Option<u64>,
    best_drive_root: Option<String>,
    best_drive_free_bytes: Option<u64>,
}

fn path_drive_root(path: &Path) -> Option<String> {
    path.components().find_map(|component| match component {
        std::path::Component::Prefix(prefix) => {
            let prefix = prefix.as_os_str().to_string_lossy();
            let prefix = prefix.trim_end_matches(|c| c == '\\' || c == '/');
            Some(format!("{prefix}\\"))
        }
        _ => None,
    })
}

#[cfg(windows)]
fn windows_free_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let mut existing = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    while !existing.exists() {
        if !existing.pop() {
            return None;
        }
    }
    let wide: Vec<u16> = existing.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free_bytes = 0u64;
    let ok = unsafe {
        get_disk_free_space_ex_w(
            wide.as_ptr(),
            &mut free_bytes,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free_bytes)
}

#[cfg(not(windows))]
fn windows_free_bytes(_path: &Path) -> Option<u64> {
    None
}

#[cfg(windows)]
fn best_local_drive() -> (Option<String>, Option<u64>) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    let mut best: Option<(String, u64)> = None;
    for letter in b'A'..=b'Z' {
        let root = format!("{}:\\", char::from(letter));
        let wide: Vec<u16> = OsStr::new(&root).encode_wide().chain(std::iter::once(0)).collect();
        if unsafe { get_drive_type_w(wide.as_ptr()) } != 3 {
            continue;
        }
        if let Some(free) = windows_free_bytes(Path::new(&root)) {
            if best.as_ref().map(|(_, current)| free > *current).unwrap_or(true) {
                best = Some((root, free));
            }
        }
    }
    best.map(|(root, free)| (Some(root), Some(free))).unwrap_or((None, None))
}

#[cfg(not(windows))]
fn best_local_drive() -> (Option<String>, Option<u64>) {
    (None, None)
}

fn drive_space_info(target_path: &Path) -> DriveSpaceInfo {
    let absolute = std::path::absolute(target_path).unwrap_or_else(|_| target_path.to_path_buf());
    let drive_root = path_drive_root(&absolute);
    let free_bytes = windows_free_bytes(&absolute);
    let (best_drive_root, best_drive_free_bytes) = best_local_drive();
    DriveSpaceInfo { drive_root, free_bytes, best_drive_root, best_drive_free_bytes }
}

#[tauri::command]
fn get_drive_space_info(s: State<'_, AppState>, target_path: String) -> DriveSpaceInfo {
    let target = if target_path.trim().is_empty() {
        s.default_dir.as_path()
    } else {
        Path::new(&target_path)
    };
    drive_space_info(target)
}

/// Dialog helper: probe a pasted URL (HEAD, then ranged GET; Content-Disposition or redirected
/// URL name) and return the cleaned game title. Writes nothing to disk.
#[tauri::command]
async fn probe_download_url(s: State<'_, AppState>, url: String, target_path: Option<String>) -> Res<ProbeInfo> {
    let target_path = target_path
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| s.default_dir.clone());
    let space = drive_space_info(&target_path);
    let p = artemis_core::engine::probe_game_info(url.trim(), &HashMap::new()).await.map_err(err)?;
    Ok(ProbeInfo {
        title: p.title,
        filename: p.filename,
        folder: p.folder,
        content_length_bytes: p.content_length_bytes,
        drive_root: space.drive_root,
        free_bytes: space.free_bytes,
        best_drive_root: space.best_drive_root,
        best_drive_free_bytes: space.best_drive_free_bytes,
    })
}

#[tauri::command]
fn get_downloads(s: State<'_, AppState>) -> Vec<JobSnapshot> {
    s.dm.jobs()
}

#[tauri::command]
fn notify_download_queue_finished(app: AppHandle) -> Res<()> {
    app.notification()
        .builder()
        .title("Downloads complete")
        .body("All downloads have finished successfully.")
        .show()
        .map_err(err)
}

#[cfg(windows)]
fn spawn_power_command(program: &str, args: &[&str]) -> Res<()> {
    use std::os::windows::process::CommandExt;
    Command::new(program)
        .args(args)
        .creation_flags(0x08000000)
        .spawn()
        .map(|_| ())
        .map_err(err)
}

#[cfg(not(windows))]
fn spawn_power_command(_program: &str, _args: &[&str]) -> Res<()> {
    Err("System power actions are only supported on Windows.".into())
}

#[tauri::command]
fn system_power_action(action: String) -> Res<()> {
    match action.as_str() {
        "sleep" => spawn_power_command("rundll32.exe", &["powrprof.dll,SetSuspendState", "0", "1", "0"]),
        "shutdown" => spawn_power_command("shutdown.exe", &["/s", "/t", "0"]),
        _ => Err(format!("Unsupported system power action: {action}")),
    }
}

/// action: pause | resume | start_now | cancel | remove | pause_all | resume_all | clear_finished
/// Returns 0 when the engine refused (e.g. pausing a single-stream download).
#[tauri::command]
fn dl_action(app: AppHandle, s: State<'_, AppState>, action: String, id: Option<String>) -> Res<usize> {
    let id = id.unwrap_or_default();
    let dm = &s.dm;
    let r = match action.as_str() {
        "pause" => dm.pause(&id) as usize,
        "resume" => dm.resume(&id) as usize,
        "start_now" => dm.start_now(&id) as usize,
        "cancel" => dm.cancel(&id) as usize,
        "remove" => {
            dm.remove(&id);
            1
        }
        "pause_all" => {
            dm.pause_all();
            1
        }
        "resume_all" => {
            dm.resume_all();
            1
        }
        "clear_finished" => dm.clear_finished(),
        other => return Err(format!("unknown action: {other}")),
    };
    tick(&app, dm);
    Ok(r)
}

/// What to import from a finished download: the primary game .exe of the folder, or, when the
/// folder itself has none, every immediate subfolder that looks like a game.
fn detect_games(dir: &Path, hint: &str, known: &HashSet<String>) -> Vec<ScanResult> {
    if let Some(exe) = library::find_primary_exe(dir, hint, 3) {
        return vec![ScanResult { title: hint.to_string(), folder: dir.to_path_buf(), exe: Some(exe) }];
    }
    library::scan_parent_folder(dir, known).into_iter().filter(|r| r.exe.is_some()).collect()
}

fn send_completion_notification(
    app: &AppHandle,
    dm: &DownloadManager,
    job_id: &str,
    path: &Path,
    extracted: bool,
    imported_titles: &[String],
) {
    let title = if extracted { "Extraction Complete" } else { "Download Complete" };
    let body = match imported_titles {
        [one] => format!("{one} is ready in your library."),
        many if many.len() > 1 => format!("{} games were added to your library.", many.len()),
        _ => {
            let name = dm
                .job(job_id)
                .map(|j| j.filename)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    path.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "Download".into())
                });
            if extracted {
                format!("{name} finished extracting.")
            } else {
                format!("{name} finished downloading.")
            }
        }
    };
    let _ = app.notification().builder().title(title).body(body).show();
}

/// Auto-import: right after a download (and extraction) completes, detect the game, add it to
/// the library, write the result line on the download card and fetch its Steam poster.
/// Runs for downloads queued with "Add to library" and, when the Settings toggle is on, for
/// every successfully extracted archive.
#[allow(clippy::too_many_arguments)]
async fn on_completed(
    app: AppHandle, dm: DownloadManager, lib: Library, covers: PathBuf,
    job: String, url: String, path: String, extracted: bool, archive: ArchiveFate,
) {
    let pending = lib.pop_pending(&url);
    let should_import = pending.is_some() || (extracted && ui_bool(&lib, "auto_import", true));
    let path_buf = PathBuf::from(&path);

    let mut ids: Vec<String> = Vec::new();
    let mut imported_titles: Vec<String> = Vec::new();

    if should_import {
        let hint = pending
            .as_ref()
            .map(|p| p.title.trim().to_string())
            .filter(|t| !t.is_empty())
            .or_else(|| dm.job(&job).map(|j| j.title.trim().to_string()).filter(|t| !t.is_empty()))
            .unwrap_or_else(|| {
                library::clean_title(
                    &path_buf
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            });

        let mut found: Vec<ScanResult> = Vec::new();
        let mut already = false;
        if path_buf.is_dir() {
            let known = lib.known_dirs();
            already = known.contains(&library::norm_path(&path_buf));
            if !already {
                let (d, h) = (path_buf.clone(), hint.clone());
                found = tauri::async_runtime::spawn_blocking(move || detect_games(&d, &h, &known))
                    .await
                    .unwrap_or_default();
            }
        } else if path_buf.extension().map(|e| e.eq_ignore_ascii_case("exe")).unwrap_or(false) {
            found.push(ScanResult {
                title: hint.clone(),
                folder: library::infer_install_dir(&path_buf).unwrap_or_default(),
                exe: Some(path_buf.clone()),
            });
        }

        for (i, r) in found.iter().enumerate() {
            let id = match (&pending, i) {
                (Some(p), 0) => p.id.clone(),
                _ => format!("{}{:02x}", library::new_id(), i),
            };
            let exe = r.exe.as_ref().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
            if lib.add_game(&r.title, &r.folder.to_string_lossy(), &exe, Some(id.clone()), false).is_ok() {
                detect_into(&lib, &id);
                ids.push(id);
                imported_titles.push(r.title.clone());
            }
        }
        if !ids.is_empty() {
            let _ = lib.save();
        }

        // ---- result line on the download card, e.g.  Extracted, imported "X", and removed archive
        let mut parts = vec![if extracted { "Extracted" } else { "Downloaded" }.to_string()];
        match ids.len() {
            0 if already => parts.push("already in your library".into()),
            0 if !path_buf.is_dir() => parts.push("not imported (the archive was not extracted)".into()),
            0 => parts.push("no game .exe found to import".into()),
            1 => parts.push(format!("imported \"{}\"", found[0].title)),
            n => parts.push(format!("imported {n} games")),
        }
        parts.extend(archive.phrase().map(String::from));
        dm.set_summary(&job, join_phrases(&parts));
        tick(&app, &dm);
    }

    if ui_bool(&lib, "notify_on_complete", true) {
        send_completion_notification(&app, &dm, &job, &path_buf, extracted, &imported_titles);
    }

    if ids.is_empty() {
        return;
    }

    let _ = app.emit("library-changed", ());
    let title = if ids.len() == 1 {
        imported_titles[0].clone()
    } else {
        format!("{} games", ids.len())
    };
    let _ = app.emit("game-added", json!({ "id": ids[0], "title": title }));
    for id in ids {
        cover_job(app.clone(), lib.clone(), covers.clone(), id, true).await;
    }
}

fn spawn_event_forwarder(app: AppHandle, dm: DownloadManager, lib: Library, covers: PathBuf) {
    tauri::async_runtime::spawn(async move {
        let mut rx = dm.subscribe();
        let mut had_active_downloads = false;
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let _ = app.emit("dl-event", ev.clone());
                    if let Event::Completed { id, url, path, extracted, archive } = &ev {
                        tauri::async_runtime::spawn(on_completed(
                            app.clone(), dm.clone(), lib.clone(), covers.clone(),
                            id.clone(), url.clone(), path.clone(), *extracted, *archive,
                        ));
                    }
                    let has_active_downloads = dm.jobs().iter().any(|job| job.status.is_running());
                    if had_active_downloads && !has_active_downloads {
                        request_memory_trim();
                    }
                    had_active_downloads = has_active_downloads;
                    tick(&app, &dm);
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
}

/// Smooth progress: push a full snapshot ~3x/s while something is running.
fn spawn_ticker(app: AppHandle, dm: DownloadManager) {
    tauri::async_runtime::spawn(async move {
        let mut was_active = false;
        loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let jobs = dm.jobs();
            let active = jobs.iter().any(|j| j.status.is_running() || !j.notice.is_empty());
            if active || was_active {
                let _ = app.emit("downloads", jobs);
            }
            was_active = active;
        }
    });
}

fn spawn_hidden_memory_trim(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5 * 60));
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(window) = app.get_webview_window("main") else { continue };
            if !window.is_visible().unwrap_or(true) || window.is_minimized().unwrap_or(false) {
                request_memory_trim();
            }
        }
    });
}

// --------------------------------------------------------------------------- //
// System tray
// --------------------------------------------------------------------------- //
fn show_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

// --------------------------------------------------------------------------- //
// Global summon hotkey (Ctrl+Alt+A)
// --------------------------------------------------------------------------- //
fn summon_shortcut() -> Shortcut {
    Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyA)
}

/// Hidden / minimized / unfocused -> show + unminimize + focus.
/// Visible and focused -> hide to the tray (when "minimize to tray" is on) or minimize.
fn toggle_main_window(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else { return };
    let active = win.is_visible().unwrap_or(false)
        && !win.is_minimized().unwrap_or(false)
        && win.is_focused().unwrap_or(false);
    if active {
        if ui_bool(&app.state::<AppState>().lib, "minimize_to_tray", false) {
            let _ = win.hide();
            request_memory_trim();
        } else {
            let _ = win.minimize();
            request_memory_trim();
        }
    } else {
        show_main_window(app);
    }
}

/// Register / unregister Ctrl+Alt+A. Safe to call repeatedly with the same value. A failure (usually
/// another app already owns the combination) is returned and remembered for the Settings dialog.
fn apply_summon_hotkey(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let gs = app.global_shortcut();
    let registered = gs.is_registered(summon_shortcut());
    let result = if enabled && !registered {
        gs.register(summon_shortcut())
            .map_err(|e| format!("Ctrl+Alt+A could not be registered (another app may be using it): {e}"))
    } else if !enabled && registered {
        gs.unregister(summon_shortcut()).map_err(|e| format!("Ctrl+Alt+A could not be unregistered: {e}"))
    } else {
        Ok(())
    };
    if let Some(st) = app.try_state::<AppState>() {
        if let Ok(mut slot) = st.hotkey_error.lock() {
            *slot = if enabled { result.as_ref().err().cloned() } else { None };
        }
    }
    result
}

fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let show_i = MenuItem::with_id(app, "show", "Show Artemis", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_i, &quit_i])?;
    let mut builder = TrayIconBuilder::with_id("artemis-tray")
        .tooltip("ARTEMIS")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

// --------------------------------------------------------------------------- //
// Boot
// --------------------------------------------------------------------------- //
fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() == ShortcutState::Pressed && *shortcut == summon_shortcut() {
                        toggle_main_window(app);
                    }
                })
                .build(),
        )
        .on_window_event(|window, event| {
            if let WindowEvent::Focused(false) = event {
                let window = window.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if !window.is_visible().unwrap_or(true) || window.is_minimized().unwrap_or(false) {
                        request_memory_trim();
                    }
                });
            }
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    let s = window.state::<AppState>();
                    if ui_bool(&s.lib, "minimize_to_tray", false) {
                        api.prevent_close();
                        let _ = window.hide();
                        request_memory_trim();
                    }
                }
            }
        })
        .setup(|app| {
            let data = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data)?;
            let covers = data.join("covers");
            let default_dir = app
                .path()
                .download_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("Artemis Games");

            let lib = Library::load(data.join("artemis_library.json"));
            let st = settings_from_ui(&lib.ui(), &default_dir);
            let cfg = ManagerConfig {
                max_concurrent: st.max_concurrent.clamp(1, 10),
                default_dir: PathBuf::from(&st.download_dir),
                speed_limit_bps: (st.speed_limit_mbps.max(0.0) * 1_000_000.0) as u64,
                queue_file: Some(data.join("artemis_queue.json")),
                extractor: ExtractorPref::parse(&st.extractor),
            };
            // DownloadManager::new needs a Tokio runtime context; setup() runs outside one.
            let dm = tauri::async_runtime::block_on(async { DownloadManager::new(cfg) });

            spawn_event_forwarder(app.handle().clone(), dm.clone(), lib.clone(), covers.clone());
            spawn_ticker(app.handle().clone(), dm.clone());
            app.manage(AppState {
                dm, lib, covers, default_dir, no_hero: Mutex::default(), hotkey_error: Mutex::default(),
                running: Mutex::default(), uninstalling: Mutex::default(),
            });
            spawn_hidden_memory_trim(app.handle().clone());
            if st.global_hotkey {
                if let Err(e) = apply_summon_hotkey(app.handle(), true) {
                    eprintln!("artemis: {e}"); // also shown in Settings
                }
            }
            setup_tray(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_settings, save_settings, refresh_extractors, check_for_app_update,
            get_games, get_play_sessions, save_game_notes, add_game, edit_game, toggle_favorite, remove_game, launch_game, uninstall_game_files,
            locate_game_folder, move_game_install_dir,
            open_path, clean_name, detect_exe, scan_folder, import_games,
            refetch_cover, fetch_missing_covers, set_custom_cover, set_custom_hero, set_cover_url, search_steam, apply_steam_cover,
            ensure_hero, fetch_game_hero_assets, get_install_size, get_library_disk_usage, refresh_game_metadata, create_desktop_shortcut, get_running_games,
            check_game_version_status, detect_build_info, open_url, exit_app,
            add_download, probe_download_url, get_drive_space_info, get_downloads, dl_action,
            notify_download_queue_finished, system_power_action,
        ])
        .build(tauri::generate_context!())
        .expect("error while building ARTEMIS")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                // pause running jobs + flush .meta.json / queue so everything resumes next launch
                let dm = app.state::<AppState>().dm.clone();
                tauri::async_runtime::block_on(async move { dm.shutdown().await });
            }
        });
}

#[cfg(test)]
mod uninstall_tests {
    use super::*;

    #[test]
    fn uninstall_target_must_be_a_game_folder_not_a_protected_parent() {
        let root = std::env::temp_dir().join(format!("artemis-uninstall-{}", library::new_id()));
        let game_dir = root.join("games").join("Example");
        let protected_dir = root.join("app-data").join("covers");
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::create_dir_all(&protected_dir).unwrap();

        assert!(safe_uninstall_dir(&game_dir, &[root.join("app-data")]).is_ok());
        assert!(safe_uninstall_dir(&root, &[protected_dir.clone()]).is_err());
        assert!(safe_uninstall_dir(&root.join("games"), &[game_dir]).is_err());

        std::fs::remove_dir_all(root).unwrap();
    }
}