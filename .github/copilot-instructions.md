# ARTEMIS Project Instructions

## Architecture

- **Core (`artemis-core`, `src/`)**: `src/lib.rs` exports the Rust `engine` and `library` modules. `src/engine.rs` owns HTTP downloads, queue persistence, extraction, and naming; `src/library.rs` owns game/library persistence, Steam metadata/art, install-folder helpers, and play-session history.
- **Desktop app (`src-tauri/`)**: Tauri v2 shell in `src-tauri/src/main.rs`. It manages the core, registers frontend-callable functions with `tauri::generate_handler!`, and forwards Rust events to the webview.
- **Frontend (`ui/`)**: `ui/index.html`, `ui/styles.css`, and `ui/app.js`. Keep it vanilla HTML/CSS/JavaScript with no framework or bundler. Tauri APIs are accessed with `window.__TAURI__`; use `invoke` for commands and `listen` for events.
- **Persistent data**: `artemis_library.json` in Tauri's app-data directory stores games, UI settings, and completed play sessions. `artemis_queue.json` plus per-file `.part` / `.meta.json` files persist download work.

## Tauri Commands and Events

- Add every frontend command to both its Rust `#[tauri::command]` function and the `generate_handler!` list in `src-tauri/src/main.rs`. Rust snake_case command arguments are passed from JavaScript as camelCase keys (for example, `gameId`).
- Registered command groups: settings (`get_settings`, `save_settings`, `refresh_extractors`); library (`get_games`, `get_play_sessions`, `save_game_notes`, `add_game`, `edit_game`, `toggle_favorite`, `remove_game`, `launch_game`, `uninstall_game_files`, `locate_game_folder`, `move_game_install_dir`); storage (`get_install_size`, `get_library_disk_usage`, `get_drive_space_info`, `open_path`); artwork/metadata (`refetch_cover`, `fetch_missing_covers`, `set_custom_cover`, `set_custom_hero`, `set_cover_url`, `search_steam`, `apply_steam_cover`, `ensure_hero`, `fetch_game_hero_assets`, `refresh_game_metadata`, `check_game_version_status`, `detect_build_info`); downloads (`add_download`, `probe_download_url`, `get_downloads`, `dl_action`, `notify_download_queue_finished`, `system_power_action`); utilities (`clean_name`, `detect_exe`, `scan_folder`, `import_games`, `create_desktop_shortcut`, `get_running_games`, `open_url`, `exit_app`).
- Keep long filesystem and network work off the UI thread with `tauri::async_runtime::spawn_blocking` or async Rust APIs.
- Rust emits `downloads`, `dl-event`, `library-changed`, `game-metadata-updated`, `cover-updated`, `game-added`, `game-started`, `game-stopped`, and `install-move-progress`. Subscribe in the frontend during `boot()`.
- `Library::save()` writes a temporary JSON file and renames it into place. Add `#[serde(default)]` to new persisted fields so existing library files continue to load.

## Steam, Artwork, and Game Metadata

- Steam search uses the Store search/suggestion endpoints and ranks candidates before saving a Steam app ID.
- Steam poster art is tried first at the vertical 600×900 Steam library-art URLs (including the 2× variant). If unavailable and `steamgriddb_api_key` is configured, silently try SteamGridDB's static 600×900 grids; use Steam's `header.jpg` as the final fallback. Details hero art falls back from Steam `library_hero.jpg` to Steam Store backgrounds and then SteamGridDB heroes; user-selected hero artwork is preserved.
- Steam `appdetails` supplies descriptions, developer/publisher, release date, and genres. User-selected custom covers must not be overwritten by bulk fetching.
- SteamCMD's public-branch API (`api.steamcmd.net/v1/info/<appid>`) provides exact build IDs and update dates. Steam News provides announced dotted versions/builds; the version checker compares version-style installs with announced versions and otherwise prefers the SteamCMD build ID.
- Game metadata, Steam app IDs, installed/latest builds, and last-check dates belong on the persisted `Game` model in `src/library.rs`.

## Download Queue and Auto-Naming

- `DownloadManager` runs concurrent HTTP range connections under a shared bandwidth limiter, retries failures, and persists resumable job state. Restored active jobs return as paused; duplicate active URLs are rejected.
- `probe_download_url` inspects headers/redirects without writing files. Clean the discovered filename into a game title, make the folder name Windows-safe, and resolve name collisions with numbered folders.
- Download completion actions are one-shot UI settings: trigger only after the queue reaches zero with at least one clean completion, persist `nothing` before running an action, and keep shutdown behind a cancellable 60-second countdown. Include paused jobs when determining whether the queue is still pending.
- `probe_download_url` reports server content length and destination-drive free space; `get_drive_space_info` supplies a fresh free-space check and the fixed local drive with the most available space. Show a warning when free space is below twice the archive size.
- Per-game `notes` are optional persisted text and are saved through `save_game_notes`; keep autosave failures visible to the user.
- `add_download` uses a base output directory when `game_folder` is enabled. A blank user title means detect the name from the actual response filename. `PendingInstall` connects a download to optional library auto-import.
- ZIP extraction uses the Rust ZIP crate; RAR/7z use visible WinRAR or 7-Zip processes. Only delete an archive after a clean extraction. **Never pass `-ibck` to WinRAR.**

## Game Launching, Sessions, and Shortcuts

- `launch_game` validates the executable, prevents duplicate launches, and tracks elapsed time with `Instant`. On process exit, persist a `PlaySession` (`game_id`, title snapshot, epoch `started_at`, and `duration_seconds`), update aggregate playtime, and keep only the latest 50 sessions.
- `get_running_games` returns current elapsed seconds; `game-started` and `game-stopped` keep the UI current.
- Ctrl+Alt+A is registered with `tauri-plugin-global-shortcut`. It shows/focuses a hidden window, or minimizes/hides an already focused window according to the minimize-to-tray setting. Surface registration conflicts in Settings.
- The Storage Manager gets per-game sizes from `get_library_disk_usage`. `uninstall_game_files` must only delete the selected game's safe install directory, refuse running games and protected/root/symlink paths, and leave the library entry marked uninstalled. The UI must show the exact path and estimated freed space and require explicit confirmation before invoking it.

## Frontend Appearance and Stats

- Theme tokens are `--bg`, `--surface`, `--surface-elevated`, `--border`, `--text`, and `--accent`; legacy aliases such as `--panel`, `--panel2`, `--line`, and `--acc` map to those tokens. Use the tokens for new UI surfaces and controls.
- Theme and accent choices plus the ambient poster glow toggle live in the existing UI settings map. Keep theme selection in sync with `html[data-theme]`; accent overrides must accept only six-digit hex colors.
- Stats uses persisted completed sessions, `Game.genres`, aggregate library playtime, and per-game install sizes. Keep disk scans off the UI thread and make missing metadata/files explicit in the view.
- The hover glow samples local poster art but must fall back to the active accent if image sampling is unavailable.

## Safety and Verification

- Keep WinRAR extraction visible; never add `-ibck`.
- Do not delete game files from `remove_game`; it removes only the library entry and cached artwork. File deletion belongs to the confirmed, guarded `uninstall_game_files` command or to `move_game_install_dir` only after the copied destination is verified and the library update is saved.
- Never launch `cargo tauri dev` or open GUI windows during tasks. Verify Rust changes only with `cargo check --workspace`; let the user run `cargo tauri dev` themselves after clicking **Keep**.
