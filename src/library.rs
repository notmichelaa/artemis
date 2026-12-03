//! library.rs - ARTEMIS game library (Rust port of `library.py`).
//!
//! * `Library`        `artemis_library.json` (same schema as the Python launcher: games,
//!                    queued URL installs, UI prefs) with atomic saves
//! * `clean_title()`  strips scene / repack tags, keeps sequel numbers and years
//! * `infer_game_name()` archive / download file name -> game title (`Cyberpunk.2077.v2.1.Repack.rar` -> `Cyberpunk 2077`)
//! * `fetch_cover()`  Steam `storesearch` -> `search/suggest` fallback -> ranked match ->
//!                    `library_600x900.jpg` (then `_2x`, optional SteamGridDB 600x900, then `header.jpg`) saved in `covers/`
//! * `find_exe()`     largest non-junk `.exe` within 3 folder levels
//! * `find_primary_exe()` smarter pick for freshly extracted games (skips installers, prefers a name match)
//! * `fetch_steam_metadata()` Steam `appdetails` -> description / developer / publisher / release date / genres
//! * `extract_build()` / `detect_build_light()` installed build from folder names + exe date;
//!   `fetch_latest_build()` newest build / version named in Steam's official news
//! * `split_launch_args()` quote-aware launch-argument splitter
//! * `dir_size()`    total bytes of an install folder
//! * `fetch_hero_with_fallbacks()` / `fetch_hero_logo()` for the game details view
//! * `scan_parent_folder()` bulk "Scan Folder..." helper
//!
//! No image decoding here on purpose: Steam's JPEGs are saved byte-for-byte and the webview
//! renders / crops them (CSS `object-fit: cover`), which is what makes the grid fast.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn new_id() -> String {
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:012x}", (n as u64 ^ (n >> 64) as u64) & 0xffff_ffff_ffff)
}

// --------------------------------------------------------------------------- //
// Title cleaning
// --------------------------------------------------------------------------- //
const TAGS: [&str; 17] = [
    r"\bfree\s*download\b",
    r"\bdownload\b",
    r"\brepack(?:ed)?\b",
    r"\bbuild[\s._-]*\d+[\w.]*",
    r"\bv\d+(?:[._]\d+|\s\d{1,3}\b)*[a-z]?\b", // only explicit "v1.2" style versions
    r"\bversion\s*\d[\w.]*",
    r"\b\d+(?:\.\d+){1,}\b",                    // 1.0.2 - never a bare 2077 / 2 / 3
    r"\bmulti\d*\b",
    r"\bupdate\s*\d*\b",
    r"\bportable\b",
    r"\bpre-?installed\b",
    r"\bcracked\b",
    r"\bdlcs?\b",
    r"\bx(?:64|86)\b",
    r"\b(?:gog|codex|plaza|skidrow|flt|fitgirl|dodi|elamigos|goldberg|rune|tenoke|razor1911)\b",
    r"\b(?:incl|including)\b.*$",
    r"\+\s*\d*\s*dlcs?\b.*$",
];

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("valid regex"))
}

/// `Cyberpunk.2077.v2.1.Repack-FitGirl` -> `Cyberpunk 2077`.
pub fn clean_title(raw: &str) -> String {
    static EXT: OnceLock<Regex> = OnceLock::new();
    static BRACKETS: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    static TAIL: OnceLock<Regex> = OnceLock::new();
    static HEAD: OnceLock<Regex> = OnceLock::new();
    static SPACES: OnceLock<Regex> = OnceLock::new();

    let mut t = re(&EXT, r"(?i)\.(zip|rar|7z|exe|iso)$").replace(raw.trim(), "").into_owned();
    t = re(&BRACKETS, r"[\[\(\{][^\]\)\}]*[\]\)\}]").replace_all(&t, " ").into_owned();
    t = t.replace('_', " ");
    let dotted = !t.trim().contains(' '); // scene-style "Game.Name.v1.0"
    let tag = re(&TAG, &format!("(?i){}", TAGS.join("|")));
    t = tag.replace_all(&t, " ").into_owned();
    if dotted {
        t = t.replace('.', " ");
    }
    t = re(&TAIL, r"[\s\-+_.,]+$").replace(&t, "").into_owned();
    t = re(&HEAD, r"^[\s\-+_.,]+").replace(&t, "").into_owned();
    t = re(&SPACES, r"\s{2,}").replace_all(&t, " ").trim().to_string();
    if t.is_empty() {
        raw.trim().to_string()
    } else {
        t
    }
}

/// Archive / download file name -> clean game title. Drops the archive extension (`.rar`, `.7z`,
/// `.zip`, `.iso`, `.exe`, ...), multi-part suffixes (`.part1.rar`, `.7z.001`) and then runs the
/// scene-tag cleaner: `Cyberpunk.2077.v2.1.Repack.rar` -> `Cyberpunk 2077`.
pub fn infer_game_name(file_name: &str) -> String {
    static MULTI: OnceLock<Regex> = OnceLock::new();
    static PART: OnceLock<Regex> = OnceLock::new();
    static EXT: OnceLock<Regex> = OnceLock::new();
    let base = file_name.rsplit(['/', '\\']).next().unwrap_or(file_name).trim();
    let mut t = re(&MULTI, r"(?i)\.(?:7z|zip|rar)\.\d{3}$").replace(base, "").into_owned();
    t = re(&PART, r"(?i)\.part\d+\.rar$").replace(&t, "").into_owned();
    t = re(&EXT, r"(?i)(?:\.tar)?\.(?:zip|rar|7z|exe|iso|bin|gz|tgz|r\d{2})$").replace(&t, "").into_owned();
    clean_title(&t)
}

/// Alias of [`infer_game_name`] (same cleaner, name used by the download pipeline).
pub fn clean_game_title(raw: &str) -> String {
    infer_game_name(raw)
}

// --------------------------------------------------------------------------- //
// .exe detection + bulk folder scan
// --------------------------------------------------------------------------- //
fn junk_exe(name: &str) -> bool {
    static JUNK: OnceLock<Regex> = OnceLock::new();
    re(
        &JUNK,
        r"(?i)^(unins\d*|unitycrashhandler(32|64)|dxsetup|vc_?redist.*|vcredist.*|crashreportclient|crashpad_handler|notification_helper|oalinst|ue4prereqsetup.*|unrealcefsubprocess|createdump|dotnet.*)\.exe$",
    )
    .is_match(name)
}

/// Largest non-junk `.exe` within `max_depth` levels below `folder` (None if there is none).
pub fn find_exe(folder: &Path, max_depth: usize) -> Option<PathBuf> {
    let mut best: Option<(u64, PathBuf)> = None;
    let mut stack = vec![(folder.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let path = e.path();
            if ft.is_dir() {
                if depth < max_depth {
                    stack.push((path, depth + 1));
                }
            } else {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.to_ascii_lowercase().ends_with(".exe") && !junk_exe(&name) {
                    let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                    if best.as_ref().map(|(s, _)| size > *s).unwrap_or(true) {
                        best = Some((size, path));
                    }
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Setup / config / crash-handler style executables: never the game itself unless nothing else exists.
fn installer_like(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(
        &RE,
        r"(?i)(^|[^a-z])(setup|install(er)?|config(urator)?|crash\w*|helper|updater|patch(er)?|redist\w*|vcredist\w*|dxwebsetup)([^a-z]|$)",
    )
    .is_match(name)
}

/// The most likely "main" game executable below `folder` (None if there is no .exe at all).
/// Score = sqrt(size in MB) + 12 * name similarity to `title_hint` - 1.5 * depth. Installer-like
/// names are only used as a last resort. Good for freshly extracted repacks, where the biggest
/// `.exe` is often a launcher or a tool rather than the game.
pub fn find_primary_exe(folder: &Path, title_hint: &str, max_depth: usize) -> Option<PathBuf> {
    let hint = norm_name(&clean_title(title_hint));
    let mut best: Option<(f64, PathBuf)> = None;
    let mut fallback: Option<(u64, PathBuf)> = None;
    let mut stack = vec![(folder.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let path = e.path();
            if ft.is_dir() {
                if depth < max_depth {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.to_ascii_lowercase().ends_with(".exe") || junk_exe(&name) {
                continue;
            }
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            if installer_like(&name) {
                if fallback.as_ref().map(|(s, _)| size > *s).unwrap_or(true) {
                    fallback = Some((size, path));
                }
                continue;
            }
            let stem = Path::new(&name).file_stem().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
            let sim = if hint.is_empty() { 0.0 } else { similarity(&norm_name(&stem), &hint) };
            let score = (size as f64 / 1_048_576.0).min(2048.0).sqrt() + 12.0 * sim - 1.5 * depth as f64;
            if best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                best = Some((score, path));
            }
        }
    }
    best.map(|(_, p)| p).or_else(|| fallback.map(|(_, p)| p))
}

/// Total size in bytes of every file below `root` (symlinks are not followed, so no loops).
/// Sums all nested subdirectories recursively. Blocking: call from `spawn_blocking`.
pub fn dir_size(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

const GENERIC_BIN_DIRS: [&str; 6] = ["bin", "x64", "x86", "win64", "win32", "binaries"];

fn is_generic_bin_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .map(|name| GENERIC_BIN_DIRS.iter().any(|g| name.eq_ignore_ascii_case(g)))
        .unwrap_or(false)
}

/// Climb up past trailing generic binary directories (`bin`, `x64`, `x86`, `win64`, `win32`, `binaries`)
/// until reaching the game's root folder (without climbing past a filesystem root).
pub fn climb_generic_bin_dirs(mut dir: PathBuf) -> PathBuf {
    while is_generic_bin_dir(&dir) {
        let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty() && p.file_name().is_some()) else {
            break;
        };
        dir = parent.to_path_buf();
    }
    dir
}

/// Infer a game's root `install_dir` from its executable path, climbing past generic binary folders.
pub fn infer_install_dir(exe: &Path) -> Option<PathBuf> {
    let parent = exe.parent().filter(|p| !p.as_os_str().is_empty())?;
    Some(climb_generic_bin_dirs(parent.to_path_buf()))
}

/// Resolve a game's install root from `install_dir` (if set) or `exe_path`, climbing out of
/// generic binary subdirectories in both cases.
pub fn resolve_install_dir(install_dir: &str, exe_path: &str) -> Option<PathBuf> {
    let dir = install_dir.trim();
    if !dir.is_empty() {
        Some(climb_generic_bin_dirs(PathBuf::from(dir)))
    } else {
        let exe = exe_path.trim();
        if exe.is_empty() {
            None
        } else {
            infer_install_dir(Path::new(exe))
        }
    }
}

/// Case/absolute-normalised path string used to compare install folders.
pub fn norm_path(p: &Path) -> String {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy().trim_end_matches(['/', '\\']).to_string();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanResult {
    pub title: String,
    pub folder: PathBuf,
    pub exe: Option<PathBuf>,
}

/// Bulk scan (blocking: call from `spawn_blocking`). Every immediate subfolder of `parent`
/// that is not already in `known_dirs` -> (clean title, folder, main .exe).
pub fn scan_parent_folder(parent: &Path, known_dirs: &HashSet<String>) -> Vec<ScanResult> {
    let Ok(entries) = fs::read_dir(parent) else { return Vec::new() };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(name, _)| !name.starts_with(['.', '$']) && !name.eq_ignore_ascii_case("system volume information"))
        .collect();
    dirs.sort_by_key(|(n, _)| n.to_lowercase());
    dirs.into_iter()
        .filter(|(_, p)| !known_dirs.contains(&norm_path(p)))
        .map(|(name, folder)| {
            let title = clean_title(&name);
            let exe = find_primary_exe(&folder, &title, 3);
            ScanResult { title, exe, folder }
        })
        .collect()
}

// --------------------------------------------------------------------------- //
// Library storage (artemis_library.json)
// --------------------------------------------------------------------------- //
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Game {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub cover_path: String,
    #[serde(default)]
    pub install_dir: String,
    #[serde(default)]
    pub exe_path: String,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub playtime_seconds: f64,
    /// Epoch seconds, 0 = never.
    #[serde(default)]
    pub last_played: f64,
    #[serde(default = "now_secs")]
    pub added_at: f64,
    #[serde(default)]
    pub collections: Vec<String>,
    /// User-picked cover: bulk re-fetch leaves it alone.
    #[serde(default)]
    pub cover_custom: bool,
    /// Steam app id of the matched store page (0 = unknown); lets the details view fetch `library_hero.jpg`.
    #[serde(default)]
    pub steam_appid: u64,
    /// Cached widescreen hero art from Steam, Steam Store, SteamGridDB, or a user pick.
    #[serde(default)]
    pub hero_path: String,
    /// Cached transparent logo for the details hero.
    #[serde(default)]
    pub logo_path: String,
    /// User-picked hero artwork; automatic Steam lookups must not replace it.
    #[serde(default)]
    pub hero_custom: bool,
    /// Steam store short description (plain text).
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub developer: Option<String>,
    #[serde(default)]
    pub publisher: Option<String>,
    /// As Steam prints it, e.g. "9 Apr, 2011".
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    /// Private per-game notes, kept in the library file.
    #[serde(default)]
    pub notes: Option<String>,
    /// Command-line arguments passed to the exe on launch (quote-aware, see `split_launch_args`).
    #[serde(default)]
    pub launch_args: Option<String>,
    /// Build id (`26494769`) or version (`2.12`) of what is installed; auto-detected, editable.
    #[serde(default)]
    pub installed_build: Option<String>,
    /// e.g. "2 December 2026" (the exe's last-modified date unless edited).
    #[serde(default)]
    pub installed_build_date: Option<String>,
    /// Newest build / version named in Steam's official announcements.
    #[serde(default)]
    pub latest_build: Option<String>,
    #[serde(default)]
    pub latest_build_date: Option<String>,
    /// Date of the last "check Steam" run, e.g. "2 December 2026".
    #[serde(default)]
    pub last_version_check: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaySession {
    pub game_id: String,
    pub game_title: String,
    /// Epoch seconds.
    pub started_at: f64,
    pub duration_seconds: f64,
}

impl Game {
    /// True when the recorded install folder or executable is no longer available.
    pub fn has_missing_files(&self) -> bool {
        let install_dir = resolve_install_dir(&self.install_dir, &self.exe_path);
        !matches!(install_dir, Some(ref dir) if dir.is_dir())
            || self.exe_path.trim().is_empty()
            || !Path::new(self.exe_path.trim()).is_file()
    }

    /// Forget the Steam store info (used when the game gets matched to a different store page).
    pub fn clear_store_meta(&mut self) {
        self.description = None;
        self.developer = None;
        self.publisher = None;
        self.release_date = None;
        self.genres.clear();
    }
}

/// Split a launch-argument string the way Windows command lines work: whitespace separates
/// arguments, `"double quotes"` group words (the quotes are dropped), `\"` is a literal quote and
/// every other backslash is kept as-is (so `C:\Games\x.cfg` survives). `""` gives an empty argument.
pub fn split_launch_args(s: &str) -> Vec<String> {
    let (mut out, mut cur) = (Vec::new(), String::new());
    let (mut in_quotes, mut has_token) = (false, false);
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' if it.peek() == Some(&'"') => {
                cur.push('"');
                it.next();
                has_token = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            c => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingInstall {
    pub id: String,
    pub title: String,
}

#[derive(Default, Serialize, Deserialize)]
struct LibData {
    #[serde(default = "one")]
    version: u32,
    #[serde(default)]
    games: Vec<Game>,
    #[serde(default)]
    play_sessions: Vec<PlaySession>,
    #[serde(default)]
    pending_installs: HashMap<String, PendingInstall>,
    #[serde(default)]
    ui: serde_json::Map<String, serde_json::Value>,
}
fn one() -> u32 {
    1
}

/// Thread-safe, cheap-to-clone handle (Tauri managed state).
#[derive(Clone)]
pub struct Library {
    path: PathBuf,
    data: Arc<Mutex<LibData>>,
    save_lock: Arc<Mutex<()>>,
}

impl Library {
    /// Load `path`; a missing or unreadable file gives an empty library.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut data: LibData = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        data.version = 1;
        Self { path, data: Arc::new(Mutex::new(data)), save_lock: Arc::new(Mutex::new(())) }
    }

    pub fn save(&self) -> Result<()> {
        let _save_guard = lk(&self.save_lock);
        let bytes = serde_json::to_vec_pretty(&*lk(&self.data))?;
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut tmp = self.path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        tmp.push(".tmp");
        let tmp = self.path.with_file_name(tmp);
        let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn games(&self) -> Vec<Game> {
        lk(&self.data).games.clone()
    }

    pub fn play_sessions(&self) -> Vec<PlaySession> {
        lk(&self.data).play_sessions.clone()
    }

    /// Record a completed play session and update the game's aggregate playtime atomically.
    pub fn record_play_session(&self, session: PlaySession) -> Result<()> {
        let mut data = lk(&self.data);
        if let Some(game) = data.games.iter_mut().find(|g| g.id == session.game_id) {
            game.playtime_seconds += session.duration_seconds;
            game.last_played = session.started_at;
        }
        data.play_sessions.insert(0, session);
        data.play_sessions.truncate(50);
        drop(data);
        self.save()
    }

    pub fn get(&self, id: &str) -> Option<Game> {
        lk(&self.data).games.iter().find(|g| g.id == id).cloned()
    }

    /// `save = false` for bulk imports (call `save()` once at the end).
    pub fn add_game(&self, title: &str, install_dir: &str, exe_path: &str, id: Option<String>, save: bool) -> Result<Game> {
        let resolved_dir = resolve_install_dir(install_dir, exe_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let g = Game {
            id: id.unwrap_or_else(new_id),
            title: title.to_string(),
            cover_path: String::new(),
            install_dir: resolved_dir,
            exe_path: exe_path.to_string(),
            favorite: false,
            playtime_seconds: 0.0,
            last_played: 0.0,
            added_at: now_secs(),
            collections: Vec::new(),
            cover_custom: false,
            steam_appid: 0,
            hero_path: String::new(),
            logo_path: String::new(),
            hero_custom: false,
            description: None,
            developer: None,
            publisher: None,
            release_date: None,
            genres: Vec::new(),
            notes: None,
            launch_args: None,
            installed_build: None,
            installed_build_date: None,
            latest_build: None,
            latest_build_date: None,
            last_version_check: None,
        };
        lk(&self.data).games.push(g.clone());
        if save {
            self.save()?;
        }
        Ok(g)
    }

    /// Mutate one game in place; returns the updated copy. Does not save.
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Game)) -> Option<Game> {
        let mut d = lk(&self.data);
        let g = d.games.iter_mut().find(|g| g.id == id)?;
        f(g);
        Some(g.clone())
    }

    pub fn set_notes(&self, id: &str, notes: Option<String>) -> Result<()> {
        self.update(id, |game| {
            let notes = notes.filter(|text| !text.trim().is_empty());
            game.notes = notes;
        })
        .ok_or_else(|| anyhow::anyhow!("game not found"))?;
        self.save()
    }

    /// Update only the location fields, restoring the in-memory values if persistence fails.
    pub fn set_install_location(&self, id: &str, install_dir: &str, exe_path: &str) -> Result<Game> {
        let previous = self.get(id).ok_or_else(|| anyhow::anyhow!("game not found"))?;
        let updated = self
            .update(id, |game| {
                game.install_dir = install_dir.to_string();
                game.exe_path = exe_path.to_string();
            })
            .ok_or_else(|| anyhow::anyhow!("game not found"))?;
        if let Err(error) = self.save() {
            self.update(id, |game| {
                game.install_dir = previous.install_dir;
                game.exe_path = previous.exe_path;
            });
            return Err(error);
        }
        Ok(updated)
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        lk(&self.data).games.retain(|g| g.id != id);
        self.save()
    }

    pub fn favorites(&self) -> Vec<Game> {
        let mut v: Vec<Game> = lk(&self.data).games.iter().filter(|g| g.favorite).cloned().collect();
        v.sort_by_key(|g| g.title.to_lowercase());
        v
    }

    pub fn recent(&self, n: usize) -> Vec<Game> {
        let mut v: Vec<Game> = lk(&self.data).games.iter().filter(|g| g.last_played > 0.0).cloned().collect();
        v.sort_by(|a, b| b.last_played.total_cmp(&a.last_played));
        v.truncate(n);
        v
    }

    /// Every collection name in use, case-insensitively unique, A-Z.
    pub fn all_collections(&self) -> Vec<String> {
        let mut seen: HashMap<String, String> = HashMap::new();
        for g in lk(&self.data).games.iter() {
            for c in &g.collections {
                seen.entry(c.to_lowercase()).or_insert_with(|| c.clone());
            }
        }
        let mut v: Vec<String> = seen.into_values().collect();
        v.sort_by_key(|s| s.to_lowercase());
        v
    }

    /// Normalised install folders already in the library (for `scan_parent_folder`).
    pub fn known_dirs(&self) -> HashSet<String> {
        lk(&self.data)
            .games
            .iter()
            .filter(|g| !g.install_dir.is_empty())
            .map(|g| norm_path(Path::new(&g.install_dir)))
            .collect()
    }

    // queued URL installs (registered as games when the download finishes)
    pub fn set_pending(&self, url: &str, info: PendingInstall) -> Result<()> {
        lk(&self.data).pending_installs.insert(url.to_string(), info);
        self.save()
    }
    pub fn pop_pending(&self, url: &str) -> Option<PendingInstall> {
        let p = lk(&self.data).pending_installs.remove(url);
        if p.is_some() {
            let _ = self.save();
        }
        p
    }
    pub fn pending(&self) -> HashMap<String, PendingInstall> {
        lk(&self.data).pending_installs.clone()
    }

    // UI prefs (view / sort / installed_only ...)
    pub fn ui(&self) -> serde_json::Map<String, serde_json::Value> {
        lk(&self.data).ui.clone()
    }
    pub fn set_ui(&self, key: &str, value: serde_json::Value) {
        lk(&self.data).ui.insert(key.to_string(), value);
    }
}

// --------------------------------------------------------------------------- //
// Steam cover fetcher
// --------------------------------------------------------------------------- //
const STEAM_SEARCH: &str = "https://store.steampowered.com/api/storesearch/";
const STEAM_SUGGEST: &str = "https://store.steampowered.com/search/suggest";
const STEAM_APPDETAILS: &str = "https://store.steampowered.com/api/appdetails";
const USER_AGENT: &str = "ArtemisLauncher/0.7-rs";
const EDITION_WORDS: [&str; 8] = ["soundtrack", "bundle", "pack", "demo", "dlc", "ost", "sfx", "playtest"];
const ROMAN: [&str; 7] = ["ii", "iii", "iv", "vi", "vii", "viii", "ix"];

/// Tried in order; the first real image wins (600x900, then the 2x file, per host).
fn poster_urls(appid: u64) -> Vec<String> {
    let mut v = Vec::new();
    for host in ["shared.fastly.steamstatic.com", "shared.akamai.steamstatic.com"] {
        for file in ["library_600x900.jpg", "library_600x900_2x.jpg"] {
            v.push(format!("https://{host}/store_item_assets/steam/apps/{appid}/{file}"));
        }
    }
    v.push(format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{appid}/library_600x900.jpg"));
    v.push(format!("https://cdn.akamai.steamstatic.com/steam/apps/{appid}/library_600x900.jpg"));
    v
}

fn header_urls(appid: u64) -> Vec<String> {
    let mut v = Vec::new();
    for host in ["shared.fastly.steamstatic.com", "shared.akamai.steamstatic.com"] {
        v.push(format!("https://{host}/store_item_assets/steam/apps/{appid}/header.jpg"));
    }
    v.push(format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{appid}/header.jpg"));
    v.push(format!("https://cdn.akamai.steamstatic.com/steam/apps/{appid}/header.jpg"));
    v
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()
        .expect("failed to build HTTP client")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteamItem {
    pub id: u64,
    pub name: String,
}

#[derive(Deserialize)]
struct StoreSearch {
    #[serde(default)]
    items: Vec<StoreSearchItem>,
}
#[derive(Deserialize)]
struct StoreSearchItem {
    id: Option<u64>,
    name: Option<String>,
}

/// `storesearch` with NO category/type filtering (those hide newer releases such as
/// CONTROL Resonant); if it yields nothing, fall back to the search-suggest HTML.
pub async fn steam_search(client: &reqwest::Client, term: &str) -> Result<Vec<SteamItem>> {
    let mut items = Vec::new();
    let first = client
        .get(STEAM_SEARCH)
        .query(&[("term", term), ("l", "english"), ("cc", "US")])
        .send()
        .await
        .and_then(|r| r.error_for_status());
    if let Ok(resp) = first {
        if let Ok(parsed) = resp.json::<StoreSearch>().await {
            items = parsed
                .items
                .into_iter()
                .filter_map(|i| Some(SteamItem { id: i.id?, name: i.name.filter(|n| !n.is_empty())? }))
                .collect();
        }
    }
    if !items.is_empty() {
        return Ok(items);
    }
    let html = client
        .get(STEAM_SUGGEST)
        .query(&[("term", term), ("f", "games"), ("cc", "US"), ("l", "english")])
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    Ok(parse_suggest(&html, term))
}

fn unescape_html(s: &str) -> String {
    s.replace("&amp;", "&").replace("&quot;", "\"").replace("&#39;", "'").replace("&#x27;", "'")
        .replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ")
}

/// Pull `data-ds-appid="..."` and the visible name out of the /search/suggest HTML.
pub fn parse_suggest(html: &str, term: &str) -> Vec<SteamItem> {
    static ANCHOR: OnceLock<Regex> = OnceLock::new();
    static NAME: OnceLock<Regex> = OnceLock::new();
    static TAGS: OnceLock<Regex> = OnceLock::new();
    let anchor = re(&ANCHOR, r#"(?s)<a\b[^>]*\bdata-ds-appid="(\d+)"[^>]*>(.*?)</a>"#);
    let name_re = re(&NAME, r#"(?s)class="match_name"[^>]*>(.*?)</div>"#);
    let tag_re = re(&TAGS, r"<[^>]+>");
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in anchor.captures_iter(html) {
        let Ok(id) = m[1].parse::<u64>() else { continue };
        if !seen.insert(id) {
            continue;
        }
        let inner = m.get(2).map(|x| x.as_str()).unwrap_or("");
        let raw = name_re.captures(inner).and_then(|c| c.get(1)).map(|x| x.as_str()).unwrap_or(inner);
        let name = unescape_html(&tag_re.replace_all(raw, " "));
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push(SteamItem { id, name: if name.is_empty() { term.to_string() } else { name } });
    }
    out
}

// ---- ranking (Ratcliff/Obershelp ratio == Python's difflib.SequenceMatcher.ratio) ---- //
fn norm_name(s: &str) -> String {
    let mapped: String = s.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn matching_chars(a: &[char], b: &[char]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let (mut best, mut ai, mut bi) = (0usize, 0usize, 0usize);
    let mut prev = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        let mut cur = vec![0usize; b.len() + 1];
        for j in 1..=b.len() {
            if a[i - 1] == b[j - 1] {
                cur[j] = prev[j - 1] + 1;
                if cur[j] > best {
                    best = cur[j];
                    ai = i - best;
                    bi = j - best;
                }
            }
        }
        prev = cur;
    }
    if best == 0 {
        return 0;
    }
    best + matching_chars(&a[..ai], &b[..bi]) + matching_chars(&a[ai + best..], &b[bi + best..])
}

pub fn similarity(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    2.0 * matching_chars(&a, &b) as f64 / (a.len() + b.len()) as f64
}

fn is_number(w: &str) -> bool {
    w.chars().all(|c| c.is_ascii_digit()) || ROMAN.contains(&w)
}

/// Best (index, score). Preference: exact normalised name (1.0, wins immediately) >
/// title contained in name (~0.90, shorter first) > name contained in title (0.75) >
/// fuzzy ratio. Extra edition words and differing sequel numbers are penalised.
pub fn rank(title: &str, items: &[SteamItem]) -> Option<(usize, f64)> {
    let t = norm_name(title);
    if t.is_empty() {
        return None;
    }
    let t_words: HashSet<&str> = t.split(' ').collect();
    let t_nums: HashSet<&str> = t_words.iter().copied().filter(|w| is_number(w)).collect();
    let mut best: Option<(usize, f64)> = None;
    for (i, it) in items.iter().enumerate() {
        let name = norm_name(&it.name);
        if name == t {
            return Some((i, 1.0));
        }
        let words: Vec<&str> = name.split(' ').collect();
        let extra: Vec<&str> = words.iter().copied().filter(|w| !t_words.contains(w)).collect();
        let mut score = if format!(" {name} ").contains(&format!(" {t} ")) {
            0.90 - 0.01 * extra.len().min(10) as f64
        } else if name.len() >= 4 && format!(" {t} ").contains(&format!(" {name} ")) {
            0.75
        } else {
            similarity(&t, &name)
        };
        score -= 0.10 * extra.iter().filter(|w| EDITION_WORDS.contains(w)).count().min(2) as f64;
        let nums: HashSet<&str> = words.iter().copied().filter(|w| is_number(w)).collect();
        if nums != t_nums {
            score -= 0.20;
        }
        if best.map(|(_, s)| score > s).unwrap_or(true) {
            best = Some((i, score));
        }
    }
    best
}

// ---- image download ------------------------------------------------------------------ //
/// "jpg" / "png" / "webp" when `bytes` really is an image of at least `min_len` bytes.
fn sniff_image(bytes: &[u8], min_len: usize) -> Option<&'static str> {
    if bytes.len() < min_len {
        return None;
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

async fn fetch_image_with_min_size(
    client: &reqwest::Client,
    urls: &[String],
    min_bytes: usize,
) -> Option<(Vec<u8>, &'static str)> {
    for url in urls {
        let Ok(resp) = client.get(url).send().await else { continue };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(bytes) = resp.bytes().await else { continue };
        if let Some(ext) = sniff_image(&bytes, min_bytes) {
            return Some((bytes.to_vec(), ext));
        }
    }
    None
}

async fn fetch_image(client: &reqwest::Client, urls: &[String]) -> Option<(Vec<u8>, &'static str)> {
    fetch_image_with_min_size(client, urls, 2_000).await
}

/// Hashed-path `header_image` URL for very new apps whose asset paths can't be guessed.
async fn appdetails_header(client: &reqwest::Client, appid: u64) -> Option<String> {
    let v: serde_json::Value = client
        .get(STEAM_APPDETAILS)
        .query(&[("appids", appid.to_string().as_str()), ("cc", "us"), ("l", "english")])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    v.get(appid.to_string())?.get("data")?.get("header_image")?.as_str().map(str::to_string)
}

// ---- builds / versions ---------------------------------------------------------------- //
const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December",
];

/// Unix seconds -> `2 December 2026` (UTC calendar day).
pub fn format_long_date(epoch_secs: i64) -> String {
    let z = epoch_secs.div_euclid(86_400) + 719_468; // days since 0000-03-01
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{day} {} {year}", MONTHS[(month - 1) as usize])
}

/// Find a build id (`Build 26494769` -> `26494769`) or version (`v2.12`, `Patch 1.5.2`, `1.0.2.1`)
/// in a folder / archive name or an announcement title. `allow_bare` also accepts a bare dotted
/// number with 3+ parts (`Game 1.2.3`); dates like `2024.12.05` are never taken for versions.
pub fn extract_build(text: &str, allow_bare: bool) -> Option<String> {
    static BUILD: OnceLock<Regex> = OnceLock::new();
    static VER: OnceLock<Regex> = OnceLock::new();
    static BARE: OnceLock<Regex> = OnceLock::new();
    if let Some(c) = re(&BUILD, r"(?i)(?:^|[^a-z])build[\s._#-]*(?:id[\s._#:-]*)?(\d{4,})(?:$|[^0-9])").captures(text) {
        return Some(c[1].to_string());
    }
    if let Some(c) = re(
        &VER,
        r"(?i)(?:^|[^a-z])(?:version|ver|v|patch|update|hotfix)[\s._-]*(\d+(?:[._]\d+){1,3}[a-z]?)(?:$|[^a-z0-9])",
    )
    .captures(text)
    {
        return Some(c[1].replace('_', ".").to_ascii_lowercase());
    }
    if allow_bare {
        for c in re(&BARE, r"(?:^|[^0-9.])(\d+\.\d+\.\d+(?:\.\d+)?)(?:$|[^0-9])").captures_iter(text) {
            let parts: Vec<u32> = c[1].split('.').filter_map(|p| p.parse().ok()).collect();
            let date_like = parts.len() == 3 && (1990..=2100).contains(&parts[0]) && parts[1] <= 12 && parts[2] <= 31;
            if !date_like {
                return Some(c[1].to_string());
            }
        }
    }
    None
}

/// An exe's `ProductVersion` -> a usable version, or `None` for empty / generic values
/// (`0.0.0.0`, `1.0.0.0`, `1.0`...). `1, 2, 3, 4` style strings are accepted.
pub fn normalize_product_version(raw: &str) -> Option<String> {
    static NUM: OnceLock<Regex> = OnceLock::new();
    let cleaned = raw.trim().replace(", ", ".").replace(',', ".");
    let v = re(&NUM, r"\d+(?:\.\d+){1,3}").find(&cleaned)?.as_str().to_string();
    let parts: Vec<u64> = v.split('.').filter_map(|p| p.parse().ok()).collect();
    let all_zero = parts.iter().all(|&p| p == 0);
    let one_zero = parts.first() == Some(&1) && parts[1..].iter().all(|&p| p == 0);
    (!all_zero && !one_zero).then_some(v)
}

/// What we could work out about the installed build.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BuildInfo {
    pub build: Option<String>,
    pub date: Option<String>,
}

/// The exe's last-modified date as `2 December 2026`.
pub fn exe_modified_date(exe: &Path) -> Option<String> {
    let t = fs::metadata(exe).ok()?.modified().ok()?;
    let secs = t.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(format_long_date(secs))
}

/// Cheap detection (no process spawn): build / version from the install folder's, the exe folder's
/// or the parent folder's name (that is where an extracted archive's name ends up), date from the exe.
pub fn detect_build_light(install_dir: &str, exe_path: &str) -> BuildInfo {
    let name_of = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let exe = Path::new(exe_path.trim());
    let dir = Path::new(install_dir.trim());
    let mut names = Vec::new();
    if !install_dir.trim().is_empty() {
        names.extend(name_of(dir));
        names.extend(dir.parent().and_then(name_of));
    }
    if !exe_path.trim().is_empty() {
        names.extend(exe.parent().and_then(name_of));
    }
    BuildInfo {
        build: names.iter().find_map(|n| extract_build(n, true)),
        date: if exe_path.trim().is_empty() { None } else { exe_modified_date(exe) },
    }
}

/// Newest official announcement that names a build / version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatestBuild {
    pub build: String,
    pub date: Option<String>,
    pub title: String,
}

/// Official = developer / community announcements (`feed_type` 1) or tagged `patchnotes`; press
/// articles are ignored. Newest first; a title match wins over one found in the text.
pub fn parse_news_latest(v: &serde_json::Value) -> Option<LatestBuild> {
    let items = v.get("appnews")?.get("newsitems")?.as_array()?;
    let date_of = |i: &serde_json::Value| i.get("date").and_then(|d| d.as_i64()).unwrap_or(0);
    let mut official: Vec<&serde_json::Value> = items
        .iter()
        .filter(|i| {
            i.get("feed_type").and_then(|t| t.as_i64()) == Some(1)
                || i.get("feedname").and_then(|f| f.as_str()) == Some("steam_community_announcements")
                || i.get("tags").and_then(|t| t.as_array()).map(|t| t.iter().any(|x| x.as_str() == Some("patchnotes"))).unwrap_or(false)
        })
        .collect();
    official.sort_by_key(|i| std::cmp::Reverse(date_of(i)));
    for it in official {
        let title = it.get("title").and_then(|t| t.as_str()).unwrap_or("").trim().to_string();
        let body = clean_store_text(it.get("contents").and_then(|c| c.as_str()).unwrap_or(""));
        if let Some(build) = extract_build(&title, true).or_else(|| extract_build(&body, false)) {
            let d = date_of(it);
            return Some(LatestBuild { build, date: (d > 0).then(|| format_long_date(d)), title });
        }
    }
    None
}

const STEAM_NEWS: &str = "https://api.steampowered.com/ISteamNews/GetNewsForApp/v2/";

/// `ISteamNews/GetNewsForApp/v2/?appid=<id>&count=10&maxlength=300` -> newest official build / version.
/// Steam's public API has no build-id field, so this reads it out of announcement titles and text.
/// `Ok(None)`: the request worked but no recent announcement names a build.
pub async fn fetch_latest_build(client: &reqwest::Client, appid: u64) -> Result<Option<LatestBuild>, String> {
    let resp = client
        .get(STEAM_NEWS)
        .query(&[("appid", appid.to_string().as_str()), ("count", "10"), ("maxlength", "300")])
        .send()
        .await
        .map_err(|e| format!("Steam news request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Steam news returned HTTP {}", resp.status().as_u16()));
    }
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("Steam news was unreadable: {e}"))?;
    Ok(parse_news_latest(&v))
}

// ---- Steam store metadata (appdetails) ---------------------------------------------- //
/// Rich store info for one Steam app.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SteamMeta {
    pub description: Option<String>,
    pub developer: Option<String>,
    pub publisher: Option<String>,
    pub release_date: Option<String>,
    pub genres: Vec<String>,
}

impl SteamMeta {
    /// Copy what Steam knows onto the game; a field Steam left empty never wipes an existing value.
    pub fn apply_to(self, g: &mut Game) {
        if self.description.is_some() {
            g.description = self.description;
        }
        if self.developer.is_some() {
            g.developer = self.developer;
        }
        if self.publisher.is_some() {
            g.publisher = self.publisher;
        }
        if self.release_date.is_some() {
            g.release_date = self.release_date;
        }
        if !self.genres.is_empty() {
            g.genres = self.genres;
        }
    }
}

/// Store text -> plain one-line text (tags dropped, entities decoded, whitespace collapsed).
fn clean_store_text(s: &str) -> String {
    static BREAKS: OnceLock<Regex> = OnceLock::new();
    static TAGS: OnceLock<Regex> = OnceLock::new();
    let t = re(&BREAKS, r"(?i)<br\s*/?>|</p>").replace_all(s, " ");
    let t = re(&TAGS, r"<[^>]+>").replace_all(&t, "");
    unescape_html(&t).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Pull the fields we keep out of an `appdetails?appids=<id>` response.
pub fn parse_appdetails(v: &serde_json::Value, appid: u64) -> Option<SteamMeta> {
    let entry = v.get(appid.to_string())?;
    if !entry.get("success").and_then(serde_json::Value::as_bool).unwrap_or(false) {
        return None;
    }
    let d = entry.get("data")?;
    let text = |s: &str| Some(clean_store_text(s)).filter(|t| !t.is_empty());
    let names = |key: &str| -> Option<String> {
        let list: Vec<String> = d
            .get(key)?
            .as_array()?
            .iter()
            .filter_map(|x| x.as_str())
            .filter_map(text)
            .collect();
        (!list.is_empty()).then(|| list.join(", "))
    };
    let meta = SteamMeta {
        description: d.get("short_description").and_then(|x| x.as_str()).and_then(text),
        developer: names("developers"),
        publisher: names("publishers"),
        release_date: d
            .get("release_date")
            .and_then(|r| r.get("date"))
            .and_then(|x| x.as_str())
            .and_then(text),
        genres: d
            .get("genres")
            .and_then(|g| g.as_array())
            .map(|a| a.iter().filter_map(|g| g.get("description")?.as_str()).filter_map(text).collect())
            .unwrap_or_default(),
    };
    (meta != SteamMeta::default()).then_some(meta)
}

/// `https://store.steampowered.com/api/appdetails?appids=<id>&cc=us&l=english` -> store metadata.
/// `None` when Steam has no public store entry (region lock, removed app) or the request fails.
pub async fn fetch_steam_metadata(client: &reqwest::Client, appid: u64) -> Option<SteamMeta> {
    let v: serde_json::Value = client
        .get(STEAM_APPDETAILS)
        .query(&[("appids", appid.to_string().as_str()), ("cc", "us"), ("l", "english")])
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    parse_appdetails(&v, appid)
}

const SGDB_API_BASE: &str = "https://www.steamgriddb.com/api/v2";

#[derive(Deserialize)]
struct SgdbGameResp {
    #[serde(default)]
    success: bool,
    data: Option<SteamItem>,
}

#[derive(Deserialize)]
struct SgdbSearchResp {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    data: Vec<SteamItem>,
}

#[derive(Deserialize)]
struct SgdbGridResp {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    data: Vec<SgdbGrid>,
}

#[derive(Deserialize)]
struct SgdbGrid {
    url: Option<String>,
    #[serde(default)]
    score: f64,
    #[serde(default)]
    nsfw: bool,
    #[serde(default)]
    humor: bool,
    #[serde(default)]
    epilepsy: bool,
}

fn sgdb_search_url(query: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(&format!("{SGDB_API_BASE}/search/autocomplete")).ok()?;
    url.path_segments_mut().ok()?.push(query);
    Some(url)
}

fn sgdb_grids_urls(game_id: u64) -> [String; 2] {
    [
        format!(
            "{SGDB_API_BASE}/grids/game/{game_id}?dimensions=600x900&types=static&styles=alternate,material,no_logo&nsfw=false&humor=false&epilepsy=false"
        ),
        format!(
            "{SGDB_API_BASE}/grids/game/{game_id}?dimensions=600x900&types=static&nsfw=false&humor=false"
        ),
    ]
}

fn ranked_sgdb_grid_urls(mut grids: Vec<SgdbGrid>) -> Vec<String> {
    grids.retain(|g| !g.nsfw && !g.humor);
    grids.sort_by(|a, b| {
        a.epilepsy
            .cmp(&b.epilepsy)
            .then_with(|| b.score.total_cmp(&a.score))
    });
    grids
        .into_iter()
        .filter_map(|g| g.url.map(|u| u.trim().to_string()))
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .take(3)
        .collect()
}

async fn sgdb_get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: reqwest::Url,
    api_key: &str,
) -> Option<T> {
    let resp = client
        .get(url)
        .bearer_auth(api_key)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<T>().await.ok()
}

fn title_queries(title: &str) -> (String, Vec<String>) {
    let cleaned = clean_title(title);
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let mut queries = vec![cleaned.clone()];
    for n in [3usize, 2] {
        if words.len() > n {
            queries.push(words[..n].join(" "));
        }
    }
    queries.dedup();
    (cleaned, queries)
}

async fn fetch_sgdb_grids(
    client: &reqwest::Client,
    sgdb_id: u64,
    api_key: &str,
) -> Option<(Vec<u8>, &'static str)> {
    for raw_url in sgdb_grids_urls(sgdb_id) {
        let Some(url) = reqwest::Url::parse(&raw_url).ok() else { continue };
        let Some(resp) = sgdb_get_json::<SgdbGridResp>(client, url, api_key).await else { continue };
        if !resp.success {
            continue;
        }
        let urls = ranked_sgdb_grid_urls(resp.data);
        if urls.is_empty() {
            continue;
        }
        if let Some(img) = fetch_image(client, &urls).await {
            return Some(img);
        }
    }
    None
}

/// Optional silent SteamGridDB lookup for a 600x900 static portrait poster.
/// Returns `(bytes, ext, matched_game_name)` or `None` on blank key / miss / error.
async fn fetch_sgdb_poster(
    client: &reqwest::Client,
    title: &str,
    steam_appid: Option<u64>,
    api_key: Option<&str>,
) -> Option<(Vec<u8>, &'static str, String)> {
    let key = api_key.map(str::trim).filter(|k| !k.is_empty())?;
    if let Some(appid) = steam_appid.filter(|&id| id != 0) {
        if let Some(url) = reqwest::Url::parse(&format!("{SGDB_API_BASE}/games/steam/{appid}")).ok() {
            if let Some(resp) = sgdb_get_json::<SgdbGameResp>(client, url, key).await {
                if resp.success {
                    if let Some(game) = resp.data {
                        if let Some((bytes, ext)) = fetch_sgdb_grids(client, game.id, key).await {
                            return Some((bytes, ext, game.name));
                        }
                    }
                }
            }
        }
    }

    let (cleaned, queries) = title_queries(title);
    let mut best: Option<(SteamItem, f64)> = None;
    for q in &queries {
        let Some(url) = sgdb_search_url(q) else { continue };
        let Some(resp) = sgdb_get_json::<SgdbSearchResp>(client, url, key).await else { continue };
        if !resp.success {
            continue;
        }
        if let Some((i, score)) = rank(&cleaned, &resp.data) {
            if best.as_ref().map(|(_, s)| score > *s).unwrap_or(true) {
                best = Some((resp.data[i].clone(), score));
            }
        }
        if best.as_ref().map(|(_, s)| *s >= 0.85).unwrap_or(false) {
            break;
        }
    }
    let (item, _) = best.filter(|(_, s)| *s >= 0.55)?;
    let (bytes, ext) = fetch_sgdb_grids(client, item.id, key).await?;
    Some((bytes, ext, item.name))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverSource {
    /// Real 600x900 library poster.
    Steam,
    /// Vertical 600x900 static poster from SteamGridDB.
    #[serde(rename = "steamgriddb")]
    SteamGridDb,
    /// Landscape header.jpg (the UI should letterbox / blur it).
    Header,
    /// Nothing found: the UI draws its own gradient poster.
    None,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverResult {
    pub path: Option<PathBuf>,
    pub source: CoverSource,
    pub matched: Option<SteamItem>,
    pub sgdb_name: Option<String>,
    pub score: f64,
    pub error: Option<String>,
}

fn save_cover(dir: &Path, game_id: &str, bytes: &[u8], ext: &str) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    for other in ["jpg", "png", "webp"] {
        if other != ext {
            let _ = fs::remove_file(dir.join(format!("{game_id}.{other}")));
        }
    }
    let dest = dir.join(format!("{game_id}.{ext}"));
    let tmp = dir.join(format!("{game_id}.{ext}.tmp"));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

/// Best Steam match (score >= 0.55) for a messy title, trying the cleaned title and then its first
/// 3 / 2 words. Also returns the last network error, if any, for diagnostics.
pub async fn find_steam_app(client: &reqwest::Client, title: &str) -> (Option<(SteamItem, f64)>, Option<String>) {
    let (cleaned, queries) = title_queries(title);

    // keep the best candidate across all query variants; stop early on a clean hit (>= 0.85)
    let mut best: Option<(SteamItem, f64)> = None;
    let mut last_err = None;
    for q in &queries {
        match steam_search(client, q).await {
            Ok(items) => {
                if let Some((i, score)) = rank(&cleaned, &items) {
                    if best.as_ref().map(|(_, s)| score > *s).unwrap_or(true) {
                        best = Some((items[i].clone(), score));
                    }
                }
            }
            Err(e) => last_err = Some(format!("{e:#}")),
        }
        if best.as_ref().map(|(_, s)| *s >= 0.85).unwrap_or(false) {
            break;
        }
    }
    (best.filter(|(_, s)| *s >= 0.55), last_err)
}

/// Find the game on Steam (or SteamGridDB when configured) and save its poster to `<covers_dir>/<game_id>.<ext>`.
/// Never fails for network reasons: `CoverResult.source == None` tells the UI to draw a
/// generated poster (and `error` says why).
pub async fn fetch_cover(
    client: &reqwest::Client,
    title: &str,
    covers_dir: &Path,
    game_id: &str,
    sgdb_api_key: Option<&str>,
) -> CoverResult {
    match find_steam_app(client, title).await {
        (Some((hit, score)), _) => {
            fetch_cover_for_app(client, hit, score, covers_dir, game_id, sgdb_api_key).await
        }
        (None, err) => {
            if let Some((bytes, ext, sgdb_name)) =
                fetch_sgdb_poster(client, title, None, sgdb_api_key).await
            {
                if let Ok(p) = save_cover(covers_dir, game_id, &bytes, ext) {
                    return CoverResult {
                        path: Some(p),
                        source: CoverSource::SteamGridDb,
                        matched: None,
                        sgdb_name: Some(sgdb_name),
                        score: 1.0,
                        error: None,
                    };
                }
            }
            CoverResult {
                path: None,
                source: CoverSource::None,
                matched: None,
                sgdb_name: None,
                score: 0.0,
                error: err.or_else(|| Some("no Steam match".into())),
            }
        }
    }
}

/// Poster (Steam 600x900 / 2x -> optional SteamGridDB 600x900 -> Steam header) for a known Steam app.
pub async fn fetch_cover_for_app(
    client: &reqwest::Client,
    hit: SteamItem,
    score: f64,
    covers_dir: &Path,
    game_id: &str,
    sgdb_api_key: Option<&str>,
) -> CoverResult {
    let none = |matched: Option<SteamItem>, error: Option<String>| CoverResult {
        path: None, source: CoverSource::None, matched, sgdb_name: None, score, error,
    };
    let appid = hit.id;
    if let Some((bytes, ext)) = fetch_image(client, &poster_urls(appid)).await {
        return match save_cover(covers_dir, game_id, &bytes, ext) {
            Ok(p) => CoverResult {
                path: Some(p),
                source: CoverSource::Steam,
                matched: Some(hit),
                sgdb_name: None,
                score,
                error: None,
            },
            Err(e) => none(Some(hit), Some(e.to_string())),
        };
    }
    if let Some((bytes, ext, sgdb_name)) =
        fetch_sgdb_poster(client, &hit.name, Some(appid), sgdb_api_key).await
    {
        if let Ok(p) = save_cover(covers_dir, game_id, &bytes, ext) {
            return CoverResult {
                path: Some(p),
                source: CoverSource::SteamGridDb,
                matched: Some(hit),
                sgdb_name: Some(sgdb_name),
                score,
                error: None,
            };
        }
    }
    let mut header = fetch_image(client, &header_urls(appid)).await;
    if header.is_none() {
        if let Some(url) = appdetails_header(client, appid).await {
            header = fetch_image(client, &[url]).await;
        }
    }
    match header {
        Some((bytes, ext)) => match save_cover(covers_dir, game_id, &bytes, ext) {
            Ok(p) => CoverResult {
                path: Some(p),
                source: CoverSource::Header,
                matched: Some(hit),
                sgdb_name: None,
                score,
                error: None,
            },
            Err(e) => none(Some(hit), Some(e.to_string())),
        },
        None => {
            let msg = format!("matched \"{}\" (app {appid}) but no artwork was reachable", hit.name);
            none(Some(hit), Some(msg))
        }
    }
}

fn hero_urls(appid: u64) -> Vec<String> {
    let mut v = Vec::new();
    for host in ["shared.fastly.steamstatic.com", "shared.akamai.steamstatic.com"] {
        v.push(format!("https://{host}/store_item_assets/steam/apps/{appid}/library_hero.jpg"));
    }
    v.push(format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{appid}/library_hero.jpg"));
    v.push(format!("https://cdn.akamai.steamstatic.com/steam/apps/{appid}/library_hero.jpg"));
    v
}

fn logo_urls(appid: u64) -> Vec<String> {
    let mut v = Vec::new();
    for host in ["shared.fastly.steamstatic.com", "shared.akamai.steamstatic.com"] {
        v.push(format!("https://{host}/store_item_assets/steam/apps/{appid}/logo.png"));
    }
    v.push(format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{appid}/logo.png"));
    v.push(format!("https://cdn.akamai.steamstatic.com/steam/apps/{appid}/logo.png"));
    v
}

fn steam_store_background_urls(details: &serde_json::Value, appid: u64) -> Vec<String> {
    let Some(data) = details.get(appid.to_string()).and_then(|v| v.get("data")) else {
        return Vec::new();
    };
    ["background_raw", "background", "header_image"]
        .into_iter()
        .filter_map(|key| data.get(key)?.as_str())
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .map(str::to_string)
        .collect()
}

async fn fetch_steam_store_backgrounds(client: &reqwest::Client, appid: u64) -> Vec<String> {
    let Ok(details) = client
        .get(STEAM_APPDETAILS)
        .query(&[("appids", appid.to_string().as_str()), ("cc", "us"), ("l", "english")])
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
    else {
        return Vec::new();
    };
    let Ok(value) = details.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    steam_store_background_urls(&value, appid)
}

async fn fetch_sgdb_hero(
    client: &reqwest::Client,
    appid: u64,
    title: &str,
    api_key: &str,
) -> Option<(Vec<u8>, &'static str)> {
    let key = api_key.trim();
    if key.is_empty() {
        return None;
    }

    let mut game_ids = Vec::new();
    if let Ok(url) = reqwest::Url::parse(&format!("{SGDB_API_BASE}/games/steam/{appid}")) {
        if let Some(resp) = sgdb_get_json::<SgdbGameResp>(client, url, key).await {
            if resp.success {
                if let Some(game) = resp.data {
                    game_ids.push(game.id);
                }
            }
        }
    }
    if let Ok(url) = reqwest::Url::parse(&format!("{SGDB_API_BASE}/heroes/steam/{appid}")) {
        if let Some(resp) = sgdb_get_json::<SgdbGridResp>(client, url, key).await {
            if resp.success {
                let urls = ranked_sgdb_grid_urls(resp.data);
                if let Some(image) = fetch_image(client, &urls).await {
                    return Some(image);
                }
            }
        }
    }

    let (cleaned, queries) = title_queries(title);
    for query in queries {
        let Some(url) = sgdb_search_url(&query) else { continue };
        let Some(resp) = sgdb_get_json::<SgdbSearchResp>(client, url, key).await else { continue };
        if let Some((index, score)) = rank(&cleaned, &resp.data) {
            if score >= 0.55 {
                game_ids.push(resp.data[index].id);
            }
        }
    }
    game_ids.sort_unstable();
    game_ids.dedup();
    for game_id in game_ids {
        let Ok(url) = reqwest::Url::parse(&format!("{SGDB_API_BASE}/heroes/game/{game_id}?nsfw=false&humor=false&epilepsy=false")) else {
            continue;
        };
        let Some(resp) = sgdb_get_json::<SgdbGridResp>(client, url, key).await else { continue };
        if !resp.success {
            continue;
        }
        let urls = ranked_sgdb_grid_urls(resp.data);
        if let Some(image) = fetch_image(client, &urls).await {
            return Some(image);
        }
    }
    None
}

/// Steam's widescreen `library_hero.jpg` -> `<covers_dir>/heroes/<game_id>.jpg` (None if the app has none).
pub async fn fetch_hero(client: &reqwest::Client, appid: u64, covers_dir: &Path, game_id: &str) -> Option<PathBuf> {
    let (bytes, ext) = fetch_image(client, &hero_urls(appid)).await?;
    save_cover(&covers_dir.join("heroes"), game_id, &bytes, ext).ok()
}

/// Fetch Steam library art, then Steam Store key art, then SteamGridDB hero art.
pub async fn fetch_hero_with_fallbacks(
    client: &reqwest::Client,
    appid: u64,
    covers_dir: &Path,
    game_id: &str,
    title: &str,
    sgdb_api_key: Option<&str>,
) -> Option<PathBuf> {
    if let Some(path) = fetch_hero(client, appid, covers_dir, game_id).await {
        return Some(path);
    }
    let backgrounds = fetch_steam_store_backgrounds(client, appid).await;
    if let Some((bytes, ext)) = fetch_image(client, &backgrounds).await {
        if let Ok(path) = save_cover(&covers_dir.join("heroes"), game_id, &bytes, ext) {
            return Some(path);
        }
    }
    let key = sgdb_api_key?;
    let (bytes, ext) = fetch_sgdb_hero(client, appid, title, key).await?;
    save_cover(&covers_dir.join("heroes"), game_id, &bytes, ext).ok()
}

/// Fetch Steam's transparent logo into the artwork cache.
pub async fn fetch_hero_logo(client: &reqwest::Client, appid: u64, covers_dir: &Path, game_id: &str) -> Option<PathBuf> {
    let (bytes, ext) = fetch_image_with_min_size(client, &logo_urls(appid), 100).await?;
    save_cover(&covers_dir.join("heroes"), &format!("{game_id}_logo"), &bytes, ext).ok()
}

const MAX_COVER_BYTES: u64 = 25 * 1024 * 1024;

/// Download a user-supplied image URL (PNG / JPG / WebP, max 25 MB) into the covers cache.
pub async fn download_custom_cover(client: &reqwest::Client, url: &str, covers_dir: &Path, game_id: &str) -> Result<PathBuf> {
    let u = reqwest::Url::parse(url.trim()).map_err(|_| anyhow!("that does not look like a valid URL"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err(anyhow!("only http(s) image URLs are supported"));
    }
    let resp = client.get(u).send().await?.error_for_status()?;
    if resp.content_length().map(|n| n > MAX_COVER_BYTES).unwrap_or(false) {
        return Err(anyhow!("that image is larger than 25 MB"));
    }
    let bytes = resp.bytes().await?;
    if bytes.len() as u64 > MAX_COVER_BYTES {
        return Err(anyhow!("that image is larger than 25 MB"));
    }
    let ext = sniff_image(&bytes, 100).ok_or_else(|| anyhow!("that URL did not return a PNG, JPG or WebP image"))?;
    save_cover(covers_dir, game_id, &bytes, ext)
}

/// Copy a user-chosen image to `<covers_dir>/<game_id>.<ext>` (the UI marks `cover_custom`).
pub fn import_custom_cover(src: &Path, covers_dir: &Path, game_id: &str) -> Result<PathBuf> {
    let bytes = fs::read(src)?;
    let ext = match src.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("png") => "png",
        Some("jpg") | Some("jpeg") => "jpg",
        Some("webp") => "webp",
        Some("bmp") => "bmp",
        _ => return Err(anyhow!("unsupported image type (use png / jpg / webp / bmp)")),
    };
    fs::create_dir_all(covers_dir)?;
    let dest = covers_dir.join(format!("{game_id}.{ext}"));
    for other in ["jpg", "png", "webp", "bmp"] {
        if other != ext {
            let _ = fs::remove_file(covers_dir.join(format!("{game_id}.{other}")));
        }
    }
    fs::write(&dest, bytes)?;
    Ok(dest)
}

// --------------------------------------------------------------------------- //
// Tests
// --------------------------------------------------------------------------- //
#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("artemis-lib-{name}-{}", new_id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn clean_title_strips_tags_but_keeps_numbers() {
        let cases = [
            ("Cyberpunk.2077.v2.1.Repack-FitGirl", "Cyberpunk 2077"),
            ("Cyberpunk 2077 v2 1", "Cyberpunk 2077"),
            ("Battlefield 2042 Build 9999", "Battlefield 2042"),
            ("Elden Ring Build 12345 Free Download", "Elden Ring"),
            ("The_Witcher_3_Wild_Hunt_[GOG] (Multi5)", "The Witcher 3 Wild Hunt"),
            ("Hades v1.38290 + 5 DLCs", "Hades"),
            ("Portal.2", "Portal 2"),
            ("Left.4.Dead.2", "Left 4 Dead 2"),
            ("Left 4 Dead 2 v1.0.2.1", "Left 4 Dead 2"),
            ("Half-Life 2 Incl. DLC", "Half-Life 2"),
            ("Tekken 7 [CODEX]", "Tekken 7"),
            ("Doom 2016", "Doom 2016"),
            ("Dishonored.2.v1.77.Repack-FitGirl", "Dishonored 2"),
            ("CONTROL Resonant", "CONTROL Resonant"),
        ];
        for (raw, want) in cases {
            assert_eq!(clean_title(raw), want, "input: {raw}");
        }
    }

    #[test]
    fn infer_game_name_from_archive_file_names() {
        let cases = [
            ("Cyberpunk.2077.v2.1.Repack.rar", "Cyberpunk 2077"),
            ("Cyberpunk.2077.v2.1.Repack-FitGirl.7z", "Cyberpunk 2077"),
            ("Dishonored.2.v1.77.Repack-FitGirl.zip", "Dishonored 2"),
            ("Elden_Ring_[DODI Repack].part1.rar", "Elden Ring"),
            ("Hades.v1.38290.7z.001", "Hades"),
            ("Portal.2.zip", "Portal 2"),
            ("Left 4 Dead 2 v1.0.2.1.rar", "Left 4 Dead 2"),
            ("Tekken 7 [CODEX].iso", "Tekken 7"),
            ("https-style/path\\Doom 2016.rar", "Doom 2016"),
        ];
        for (raw, want) in cases {
            assert_eq!(infer_game_name(raw), want, "input: {raw}");
        }
        assert_eq!(clean_game_title("Portal.2.zip"), "Portal 2");
    }

    #[test]
    fn find_exe_skips_junk_and_depth() {
        let d = tmpdir("exe");
        let bin = d.join("Game").join("bin");
        fs::create_dir_all(&bin).unwrap();
        for (n, s) in [("unins000.exe", 9000), ("UnityCrashHandler64.exe", 5000), ("vc_redist.x64.exe", 7000),
                       ("Game.exe", 3000), ("Tool.exe", 100), ("dxsetup.exe", 4000)] {
            fs::write(bin.join(n), vec![0u8; s]).unwrap();
        }
        let deep = d.join("Game").join("a").join("b").join("c").join("d");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("huge.exe"), vec![0u8; 99_999]).unwrap(); // depth 5 -> ignored
        let got = find_exe(&d.join("Game"), 3).unwrap();
        assert_eq!(got.file_name().unwrap(), "Game.exe");
        assert!(find_exe(&d.join("nothing"), 3).is_none());
    }

    #[test]
    fn bulk_scan_adds_only_new_folders() {
        let d = tmpdir("scan");
        for (n, exe) in [("Dishonored.2.v1.77.Repack-FitGirl", true), ("Return of the Obra Dinn", true), ("Empty Folder", false), (".hidden", true)] {
            let f = d.join(n);
            fs::create_dir_all(f.join("bin")).unwrap();
            if exe {
                fs::write(f.join("bin").join("Game.exe"), vec![1u8; 5000]).unwrap();
            }
        }
        fs::write(d.join("loose.exe"), b"x").unwrap(); // files are ignored
        let lib = Library::load(d.join("lib.json"));
        lib.add_game("Known", d.join("Return of the Obra Dinn").to_str().unwrap(), "", None, false).unwrap();
        let found = scan_parent_folder(&d, &lib.known_dirs());
        let titles: Vec<&str> = found.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["Dishonored 2", "Empty Folder"]);
        assert!(found[0].exe.is_some() && found[1].exe.is_none());
    }

    #[test]
    fn rank_prefers_the_real_game() {
        let it = |id: u64, n: &str| SteamItem { id, name: n.to_string() };
        let pick = |title: &str, items: Vec<SteamItem>| -> Option<String> {
            rank(title, &items).filter(|(_, s)| *s >= 0.55).map(|(i, _)| items[i].name.clone())
        };
        assert_eq!(pick("Cyberpunk 2077", vec![it(1, "Cyberpunk SFX"), it(2, "Cyberpunk 2077 Soundtrack"), it(3, "Cyberpunk 2077: Phantom Liberty"), it(4, "Cyberpunk 2077")]).unwrap(), "Cyberpunk 2077");
        assert_eq!(pick("Portal", vec![it(2, "Portal 2"), it(1, "Portal")]).unwrap(), "Portal");
        assert_eq!(pick("Portal 2", vec![it(1, "Portal"), it(2, "Portal 2")]).unwrap(), "Portal 2");
        assert_eq!(pick("Left 4 Dead 2", vec![it(1, "Left 4 Dead"), it(2, "Left 4 Dead 2")]).unwrap(), "Left 4 Dead 2");
        assert_eq!(pick("Battlefield 2042", vec![it(1, "Battlefield 2042 Demo"), it(2, "Battlefield 2042")]).unwrap(), "Battlefield 2042");
        assert_eq!(pick("Hades", vec![it(1, "Hades Soundtrack"), it(2, "Hades II"), it(3, "Hades")]).unwrap(), "Hades");
        assert!(pick("Cyberpunk 2077", vec![it(1, "Cyberpunk SFX")]).is_none());
        assert!((similarity("night", "nacht") - 0.6).abs() < 1e-9); // same as difflib
    }

    #[test]
    fn primary_exe_prefers_the_game_over_installers_and_tools() {
        let d = tmpdir("primary");
        let root = d.join("Cyberpunk 2077");
        let bin = root.join("bin").join("x64");
        fs::create_dir_all(&bin).unwrap();
        fs::write(root.join("setup.exe"), vec![0u8; 900_000]).unwrap(); // biggest, but an installer
        fs::write(root.join("REDlauncher.exe"), vec![0u8; 50_000]).unwrap();
        fs::write(bin.join("Cyberpunk2077.exe"), vec![0u8; 700_000]).unwrap();
        let got = find_primary_exe(&root, "Cyberpunk.2077.v2.1.Repack-FitGirl", 3).unwrap();
        assert_eq!(got.file_name().unwrap(), "Cyberpunk2077.exe");

        let only = d.join("OnlySetup");
        fs::create_dir_all(&only).unwrap();
        fs::write(only.join("Setup.exe"), vec![0u8; 5_000]).unwrap();
        assert_eq!(find_primary_exe(&only, "Whatever", 3).unwrap().file_name().unwrap(), "Setup.exe");
        assert!(find_primary_exe(&d.join("missing"), "x", 3).is_none());
        assert!(installer_like("Game_Setup.exe") && installer_like("install.exe") && !installer_like("Cyberpunk2077.exe"));
    }

    #[test]
    fn dir_size_sums_nested_files() {
        let d = tmpdir("size");
        fs::create_dir_all(d.join("a").join("b")).unwrap();
        fs::create_dir_all(d.join("bin").join("x64")).unwrap();
        fs::write(d.join("x.bin"), vec![0u8; 3000]).unwrap();
        fs::write(d.join("a").join("y.bin"), vec![0u8; 4000]).unwrap();
        fs::write(d.join("a").join("b").join("z.bin"), vec![0u8; 500]).unwrap();
        fs::write(d.join("bin").join("x64").join("Game.exe"), vec![0u8; 250]).unwrap();
        assert_eq!(dir_size(&d), 7750);
        assert_eq!(dir_size(&d.join("nope")), 0);
    }

    #[test]
    fn infer_install_dir_climbs_generic_binary_folders() {
        let base = tmpdir("infer");
        let root = base.join("Cyb2077");
        let exe = root.join("bin").join("x64").join("Cyberpunk2077.exe");
        assert_eq!(infer_install_dir(&exe).unwrap(), root);

        for sub in ["bin", "x64", "x86", "win64", "win32", "binaries", "Bin", "Win64", "Binaries"] {
            let p = root.join(sub).join("Game.exe");
            assert_eq!(infer_install_dir(&p).unwrap(), root, "sub: {sub}");
        }

        let multi = root.join("Binaries").join("Win64").join("Shipping.exe");
        assert_eq!(infer_install_dir(&multi).unwrap(), root);

        let direct = root.join("Game.exe");
        assert_eq!(infer_install_dir(&direct).unwrap(), root);

        assert_eq!(resolve_install_dir("", exe.to_str().unwrap()).unwrap(), root);
        assert_eq!(
            resolve_install_dir(root.join("bin").to_str().unwrap(), exe.to_str().unwrap()).unwrap(),
            root
        );
        assert!(infer_install_dir(Path::new("")).is_none());
        assert!(infer_install_dir(Path::new("Game.exe")).is_none());
    }

    #[test]
    fn webp_is_sniffed_and_urls_are_listed() {
        let mut webp = b"RIFF\x00\x00\x00\x00WEBPVP8 ".to_vec();
        webp.resize(300, 0);
        assert_eq!(sniff_image(&webp, 100), Some("webp"));
        assert_eq!(sniff_image(&webp, 2_000), None); // Steam downloads still need >= 2 KB
        assert!(hero_urls(7)[0].ends_with("/apps/7/library_hero.jpg") && hero_urls(7).len() == 4);
    }

    #[test]
    fn steam_store_hero_fallbacks_keep_preferred_order() {
        let details = serde_json::json!({
            "42": { "data": {
                "background_raw": "https://cdn.example/raw.jpg",
                "background": "https://cdn.example/background.jpg",
                "header_image": "https://cdn.example/header.jpg"
            }}
        });
        assert_eq!(
            steam_store_background_urls(&details, 42),
            vec![
                "https://cdn.example/raw.jpg".to_string(),
                "https://cdn.example/background.jpg".to_string(),
                "https://cdn.example/header.jpg".to_string()
            ]
        );
    }

    #[test]
    fn suggest_html_is_parsed() {
        let html = r#"<a class="match ds_collapse_flag" data-ds-appid="3669870" data-ds-itemkey="App_3669870" href="x"><div class="match_name">CONTROL Resonant</div><div class="match_img"></div></a>
            <a class="match" data-ds-appid="870780" href="y"><div class="match_name">Control Ultimate Edition</div></a>
            <a class="match" data-ds-appid="870780" href="y"><div class="match_name">dup</div></a>
            <a class="match" data-ds-bundleid="5" href="z"><div class="match_name">Control Bundle</div></a>
            <a class="match" data-ds-appid="99" href="q"><div class="match_name">Fish &amp; Chips</div></a>"#;
        let items = parse_suggest(html, "control");
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [3669870, 870780, 99]);
        assert_eq!(items[0].name, "CONTROL Resonant");
        assert_eq!(items[2].name, "Fish & Chips");
        assert_eq!(rank("CONTROL Resonant", &items).map(|(i, _)| items[i].id), Some(3669870));
    }

    #[test]
    fn image_sniffing_rejects_placeholders() {
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpg.resize(5000, 0);
        assert_eq!(sniff_image(&jpg, 2_000), Some("jpg"));
        assert_eq!(sniff_image(b"<html>404</html>", 2_000), None);
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF], 2_000), None); // too small = 1x1 placeholder
        assert_eq!(poster_urls(3669870)[0], "https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/3669870/library_600x900.jpg");
        assert!(poster_urls(1)[1].ends_with("library_600x900_2x.jpg") && poster_urls(1).len() == 6);
    }

    #[test]
    fn library_roundtrips_python_schema() {
        let d = tmpdir("lib");
        let path = d.join("artemis_library.json");
        // a file written by the Python launcher (no collections / cover_custom fields on old entries)
        fs::write(&path, r#"{"version":1,"games":[{"id":"abc","title":"Hades","cover_path":"","install_dir":"D:\\G\\Hades","exe_path":"","favorite":true,"playtime_seconds":3600.0,"last_played":1700000000.0,"added_at":1690000000.0}],"pending_installs":{"http://u":{"id":"1","title":"T"}},"ui":{"view":"Grid"}}"#).unwrap();
        let lib = Library::load(&path);
        assert_eq!(lib.games().len(), 1);
        assert!(lib.get("abc").unwrap().collections.is_empty());
        lib.update("abc", |g| g.collections = vec!["RPGs".into(), "Co-op".into()]);
        lib.add_game("Celeste", "", "", None, true).unwrap();
        lib.update(&lib.games()[1].id.clone(), |g| g.collections.push("rpgs".into()));
        assert_eq!(lib.all_collections(), ["Co-op", "RPGs"]);
        assert_eq!(lib.recent(5).len(), 1);
        lib.save().unwrap();
        let again = Library::load(&path);
        assert_eq!(again.games().len(), 2);
        assert!(again.play_sessions().is_empty());
        assert_eq!(again.pending()["http://u"].title, "T");
        assert_eq!(again.ui()["view"], "Grid");
        assert_eq!(again.pop_pending("http://u").unwrap().id, "1");
    }

    #[test]
    fn completed_play_sessions_are_saved_newest_first_and_capped() {
        let d = tmpdir("sessions");
        let path = d.join("artemis_library.json");
        let lib = Library::load(&path);
        let game = lib.add_game("Hades", "", "", None, true).unwrap();
        for started_at in 0..55 {
            lib.record_play_session(PlaySession {
                game_id: game.id.clone(),
                game_title: game.title.clone(),
                started_at: started_at as f64,
                duration_seconds: 60.0,
            }).unwrap();
        }

        let sessions = lib.play_sessions();
        assert_eq!(sessions.len(), 50);
        assert_eq!(sessions.first().unwrap().started_at, 54.0);
        assert_eq!(sessions.last().unwrap().started_at, 5.0);
        assert_eq!(lib.get(&game.id).unwrap().playtime_seconds, 55.0 * 60.0);

        let loaded = Library::load(&path);
        assert_eq!(loaded.play_sessions().len(), 50);
        assert_eq!(loaded.play_sessions()[0].game_title, "Hades");
    }

    #[test]
    fn steam_appdetails_are_parsed_into_plain_text() {
        let v: serde_json::Value = serde_json::from_str(r#"{"620":{"success":true,"data":{
            "short_description":"The &quot;best&quot; <b>puzzle</b> game &amp; more.<br>Second line.",
            "developers":["Valve"],"publishers":["Valve","Other &amp; Co"],
            "release_date":{"coming_soon":false,"date":"9 Apr, 2011"},
            "genres":[{"id":"1","description":"Action"},{"id":"25","description":"Adventure"}]}}}"#).unwrap();
        let m = parse_appdetails(&v, 620).unwrap();
        assert_eq!(m.description.as_deref(), Some("The \"best\" puzzle game & more. Second line."));
        assert_eq!(m.developer.as_deref(), Some("Valve"));
        assert_eq!(m.publisher.as_deref(), Some("Valve, Other & Co"));
        assert_eq!(m.release_date.as_deref(), Some("9 Apr, 2011"));
        assert_eq!(m.genres, ["Action", "Adventure"]);
        assert!(parse_appdetails(&v, 1).is_none());
        let bad: serde_json::Value = serde_json::from_str(r#"{"5":{"success":false}}"#).unwrap();
        assert!(parse_appdetails(&bad, 5).is_none());
        let sparse: serde_json::Value = serde_json::from_str(r#"{"7":{"success":true,"data":{"developers":["Solo"]}}}"#).unwrap();
        let sm = parse_appdetails(&sparse, 7).unwrap();
        assert_eq!((sm.developer.as_deref(), sm.description.is_none(), sm.genres.is_empty()), (Some("Solo"), true, true));

        // apply_to never wipes existing values with empty ones
        let d = tmpdir("meta");
        let lib = Library::load(d.join("l.json"));
        let mut g = lib.add_game("Portal 2", "", "", None, false).unwrap();
        m.apply_to(&mut g);
        sm.apply_to(&mut g);
        assert_eq!((g.developer.as_deref(), g.release_date.as_deref(), g.genres.len()), (Some("Solo"), Some("9 Apr, 2011"), 2));
        g.clear_store_meta();
        assert!(g.description.is_none() && g.genres.is_empty());
    }

    #[test]
    fn dates_and_build_detection() {
        assert_eq!(format_long_date(0), "1 January 1970");
        assert_eq!(format_long_date(1_700_000_000), "14 November 2023");
        assert_eq!(format_long_date(1_796_191_444), "2 December 2026");
        let cases = [
            ("Cyberpunk.2077.Build.26494769.Repack", Some("26494769")),
            ("Game_Build_123456_Repack", Some("123456")),
            ("Hades.v1.38290.Repack", Some("1.38290")),
            ("Game_v2_12_Repack", Some("2.12")),
            ("Left 4 Dead 2 v1.0.2.1", Some("1.0.2.1")),
            ("Patch 1.5.2 Notes", Some("1.5.2")),
            ("Version 2.12", Some("2.12")),
            ("Game 1.2.3 Repack", Some("1.2.3")),
            ("Release 2024.12.05", None),
            ("Portal 2", None),
            ("Doom 2016", None),
            ("Build 123", None),
            ("Marvel2.0", None),
        ];
        for (name, want) in cases {
            assert_eq!(extract_build(name, true).as_deref(), want, "input: {name}");
        }
        assert_eq!(extract_build("Big Game 1.2.3 coming", false), None); // bare numbers only for names / titles
        assert_eq!(normalize_product_version("0.0.0.0"), None);
        assert_eq!(normalize_product_version("1.0.0.0"), None);
        assert_eq!(normalize_product_version(""), None);
        assert_eq!(normalize_product_version("2.12.0.0").as_deref(), Some("2.12.0.0"));
        assert_eq!(normalize_product_version("1, 2, 3, 4").as_deref(), Some("1.2.3.4"));
        assert_eq!(normalize_product_version("1.0.0.1").as_deref(), Some("1.0.0.1"));
    }

    #[test]
    fn installed_build_comes_from_folder_names_and_exe_date() {
        let d = tmpdir("build");
        let root = d.join("Cyberpunk 2077").join("Cyberpunk.2077.v2.1.Repack");
        let exe = root.join("bin").join("x64").join("Game.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"x").unwrap();
        let info = detect_build_light(root.to_str().unwrap(), exe.to_str().unwrap());
        assert_eq!(info.build.as_deref(), Some("2.1"));
        assert!(info.date.unwrap().contains(' ')); // "<day> <Month> <year>"
        let plain = d.join("Portal 2");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(detect_build_light(plain.to_str().unwrap(), "").build, None);
    }

    #[test]
    fn steam_news_names_the_latest_official_build() {
        let v: serde_json::Value = serde_json::from_str(r#"{"appnews":{"appid":620,"newsitems":[
            {"title":"Press: Build 99999 review","contents":"x","date":1700300000,"feedname":"pcgamer","feed_type":0,"tags":[]},
            {"title":"Weekend sale!","contents":"Big discounts, no patch here","date":1700200000,"feedname":"steam_community_announcements","feed_type":1,"tags":[]},
            {"title":"Patch 1.5.2 Notes","contents":"Fixes","date":1700000000,"feedname":"steam_community_announcements","feed_type":1,"tags":["patchnotes"]},
            {"title":"Older","contents":"Build 1111111","date":1600000000,"feedname":"steam_community_announcements","feed_type":1,"tags":[]}
        ]}}"#).unwrap();
        let l = parse_news_latest(&v).unwrap();
        assert_eq!((l.build.as_str(), l.date.as_deref()), ("1.5.2", Some("14 November 2023")));
        let body_only: serde_json::Value = serde_json::from_str(r#"{"appnews":{"newsitems":[
            {"title":"Hotfix is live","contents":"[b]Build 26494769[/b] fixes crashes","date":1700000000,"feed_type":1}]}}"#).unwrap();
        assert_eq!(parse_news_latest(&body_only).unwrap().build, "26494769");
        let none: serde_json::Value = serde_json::from_str(r#"{"appnews":{"newsitems":[{"title":"Hello","contents":"hi","date":1,"feed_type":1}]}}"#).unwrap();
        assert!(parse_news_latest(&none).is_none());
    }

    #[test]
    fn launch_args_split_respecting_quotes() {
        let v = |s: &str| split_launch_args(s);
        assert_eq!(v("-windowed -dx11"), ["-windowed", "-dx11"]);
        assert_eq!(v("  -name \"John Smith\"   -x "), ["-name", "John Smith", "-x"]);
        assert_eq!(v("\"-profile=My Profile\" -w"), ["-profile=My Profile", "-w"]);
        assert_eq!(v(r"-cfg C:\Games\a.cfg"), ["-cfg", r"C:\Games\a.cfg"]);
        assert_eq!(v("a \"\"  b"), ["a", "", "b"]);
        assert_eq!(v(r#"say \"hi\""#), ["say", "\"hi\""]);
        assert!(v("   ").is_empty() && v("").is_empty());
    }

    #[test]
    fn steamgriddb_urls_and_responses_parse_cleanly() {
        let search = sgdb_search_url("Control: Resonant / Beta").unwrap();
        assert_eq!(
            search.as_str(),
            "https://www.steamgriddb.com/api/v2/search/autocomplete/Control:%20Resonant%20%2F%20Beta"
        );
        assert_eq!(
            sgdb_grids_urls(1655),
            [
                "https://www.steamgriddb.com/api/v2/grids/game/1655?dimensions=600x900&types=static&styles=alternate,material,no_logo&nsfw=false&humor=false&epilepsy=false",
                "https://www.steamgriddb.com/api/v2/grids/game/1655?dimensions=600x900&types=static&nsfw=false&humor=false",
            ]
        );

        let s: SgdbSearchResp = serde_json::from_str(
            r#"{"success":true,"data":[{"id":1655,"name":"Hades","types":["steam"]}]}"#,
        )
        .unwrap();
        assert!(s.success && s.data.len() == 1 && s.data[0].id == 1655);

        let g: SgdbGridResp = serde_json::from_str(
            r#"{"success":true,"data":[
                {"url":"https://cdn2.steamgriddb.com/grid/nsfw.png","score":100,"nsfw":true,"humor":false,"epilepsy":false},
                {"url":"https://cdn2.steamgriddb.com/grid/humor.png","score":90,"nsfw":false,"humor":true,"epilepsy":false},
                {"url":"https://cdn2.steamgriddb.com/grid/low.png","score":12,"nsfw":false,"humor":false,"epilepsy":false},
                {"url":"https://cdn2.steamgriddb.com/grid/epilepsy.png","score":80,"nsfw":false,"humor":false,"epilepsy":true},
                {"url":"https://cdn2.steamgriddb.com/grid/top.png","score":45,"nsfw":false,"humor":false,"epilepsy":false}
            ]}"#,
        )
        .unwrap();
        let valid = ranked_sgdb_grid_urls(g.data);
        assert_eq!(
            valid,
            [
                "https://cdn2.steamgriddb.com/grid/top.png",
                "https://cdn2.steamgriddb.com/grid/low.png",
                "https://cdn2.steamgriddb.com/grid/epilepsy.png",
            ]
        );
        assert_eq!(serde_json::to_string(&CoverSource::SteamGridDb).unwrap(), r#""steamgriddb""#);
    }
}
