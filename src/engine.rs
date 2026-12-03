//! engine.rs - ARTEMIS multi-connection download engine (Rust port of `engine.py`).
//!
//! * N parallel HTTP `Range` connections per file, retries with exponential backoff
//! * one shared token-bucket bandwidth limiter for every connection of every job
//! * `<name>.part` + `<name>.meta.json` (same schema as the Python engine) so downloads
//!   survive pause / crash / restart; the server file is re-validated on resume
//! * `artemis_queue.json` (same schema as the Python engine) restores jobs as `Paused`
//! * game title detection: the real archive name (Content-Disposition / redirected URL) is cleaned
//!   with `library::infer_game_name`; downloads go to `<base>/<Game Title>/` (`(2)`, `(3)` on clashes)
//! * the same URL cannot be queued twice while a job for it is still active
//! * optional auto-extraction: `.zip` with the `zip` crate, `.rar` / `.7z` via WinRAR or 7-Zip
//!   (both detected at startup; the preferred one is configurable, with automatic fallback)
//!
//! Every public method on [`DownloadManager`] is cheap, non-blocking and callable from any
//! thread (Tauri commands included). The manager must be created inside a Tokio runtime.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use futures_util::{future::try_join_all, StreamExt};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_DISPOSITION,
    CONTENT_LENGTH, CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::library;

pub const DEFAULT_CONNECTIONS: usize = 8;
pub const DEFAULT_RETRIES: u32 = 5;
pub const DEFAULT_MAX_CONCURRENT: usize = 1;
const BACKOFF_BASE: f64 = 1.0;
const BACKOFF_MAX: f64 = 30.0;
const READ_BUFFER: f64 = 64.0 * 1024.0;
const META_VERSION: u32 = 1;
const QUEUE_VERSION: u32 = 1;
const AUTOSAVE_EVERY: Duration = Duration::from_secs(5);
const META_SAVE_EVERY: Duration = Duration::from_secs(1);
const USER_AGENT: &str = "ArtemisEngine/0.7-rs (+tokio; reqwest)";
const SEVENZIP_FALLBACKS: [&str; 2] = [
    r"C:\Program Files\7-Zip\7z.exe",
    r"C:\Program Files (x86)\7-Zip\7z.exe",
];
const WINRAR_FALLBACKS: [&str; 2] = [
    r"C:\Program Files\WinRAR\WinRAR.exe",
    r"C:\Program Files (x86)\WinRAR\WinRAR.exe",
];

fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner()) // a panicked worker must not wedge the UI
}

// --------------------------------------------------------------------------- //
// Public types
// --------------------------------------------------------------------------- //
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Queued,
    Probing,
    Downloading,
    #[serde(rename = "waiting_network")]
    WaitingNetwork,
    Extracting,
    Paused,
    #[serde(rename = "paused_disk_full")]
    PausedDiskFull,
    Completed,
    Failed,
    Cancelled,
}

impl JobStatus {
    /// Completed / Cancelled: nothing more will ever happen to the job.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }
    pub fn is_running(self) -> bool {
        matches!(self, Self::Probing | Self::Downloading | Self::WaitingNetwork | Self::Extracting)
    }
    /// Lower-case word for messages ("queued", "downloading", ...).
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Probing => "connecting",
            Self::Downloading => "downloading",
            Self::WaitingNetwork => "waiting for network",
            Self::Extracting => "extracting",
            Self::Paused => "paused",
            Self::PausedDiskFull => "paused (disk full)",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChunkSnapshot {
    pub index: usize,
    pub start: u64,
    pub end: u64, // inclusive
    pub pos: u64, // next byte to fetch
}

/// What happened to the downloaded archive after extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFate {
    /// No archive was involved (plain file, or extraction was not requested / possible).
    None,
    /// Extracted cleanly; the archive was left in place (the "delete archive" option is off).
    Kept,
    /// Extracted cleanly (exit code 0) and the archive was deleted.
    Deleted,
    /// The extractor finished with warnings (exit code 1): the archive is never deleted then.
    KeptWarnings,
    /// Extracted cleanly but the archive could not be deleted (locked / permissions).
    DeleteFailed,
}

impl ArchiveFate {
    /// Short phrase for status lines, e.g. "removed archive".
    pub fn phrase(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Kept => Some("kept archive"),
            Self::Deleted => Some("removed archive"),
            Self::KeptWarnings => Some("kept archive (extractor reported warnings)"),
            Self::DeleteFailed => Some("could not remove archive"),
        }
    }
}

/// `["Extracted", "imported \"X\"", "removed archive"]` -> `Extracted, imported "X", and removed archive`.
pub fn join_phrases(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JobSnapshot {
    pub id: String,
    pub url: String,
    pub status: JobStatus,
    pub filename: String,
    /// Game title shown on the card (custom title, or detected from the download's real file name).
    /// Empty until the server has been probed.
    pub title: String,
    pub directory: String,
    pub final_path: Option<String>,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub progress: Option<f64>,
    pub speed_bps: f64,
    pub eta_seconds: Option<f64>,
    pub supports_resume: Option<bool>,
    pub extract: bool,
    pub error: Option<String>,
    pub notice: String,
    /// Result line for finished jobs, e.g. `Extracted and removed archive`.
    pub summary: String,
    pub chunks: Vec<ChunkSnapshot>,
}

/// Pushed to every `subscribe()`r (forward these to the UI with `app.emit`).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Status { id: String, status: JobStatus },
    /// `path` is the extracted folder when the archive was unpacked, else the file.
    Completed { id: String, url: String, path: String, extracted: bool, archive: ArchiveFate },
    Failed { id: String, url: String, error: String },
}

#[derive(Debug, Clone)]
pub struct AddOptions {
    /// None -> default dir; a directory; or a full file path.
    /// With `game_folder` it is always a BASE directory (never a file path).
    pub output: Option<PathBuf>,
    /// Custom game title. `None` / blank -> detected from the Content-Disposition header or the
    /// redirected URL's file name and run through `library::infer_game_name`.
    pub title: Option<String>,
    /// Download into `<output or default dir>/<game title>/`; a clash with another job or a
    /// non-empty folder gets `(2)`, `(3)`, ... appended instead of failing.
    pub game_folder: bool,
    pub connections: usize,
    pub retries: u32,
    /// Ignore any saved .part/.meta.json progress.
    pub restart: bool,
    /// Unpack .zip/.rar/.7z into a subfolder named after the archive.
    pub extract: bool,
    /// With `extract`: delete the archive afterwards, but only if extraction finished cleanly
    /// (exit code 0). Warnings and failures always keep it.
    pub delete_archive: bool,
    /// Extra request headers (Referer, User-Agent, Cookie, ...).
    pub headers: HashMap<String, String>,
}

impl Default for AddOptions {
    fn default() -> Self {
        Self {
            output: None,
            title: None,
            game_folder: false,
            connections: DEFAULT_CONNECTIONS,
            retries: DEFAULT_RETRIES,
            restart: false,
            extract: false,
            delete_archive: false,
            headers: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ManagerConfig {
    pub max_concurrent: usize,
    pub default_dir: PathBuf,
    /// Bytes per second shared by every connection; 0 = unlimited.
    pub speed_limit_bps: u64,
    /// `artemis_queue.json`; None disables persistence.
    pub queue_file: Option<PathBuf>,
    /// Which tool unpacks `.rar` / `.7z` (falls back to the other one if missing).
    pub extractor: ExtractorPref,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            default_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            speed_limit_bps: 0,
            queue_file: None,
            extractor: ExtractorPref::Auto,
        }
    }
}

// --------------------------------------------------------------------------- //
// Errors / control flow
// --------------------------------------------------------------------------- //
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Pause,
    Cancel,
    Shutdown,
}

#[derive(Debug)]
enum JobError {
    Stopped,
    NoRange,
    DiskFull(String),
    Fatal(String),
}

/// Outcome of one network attempt.
#[derive(Debug)]
enum Attempt {
    Retry(String),
    Stop,
    NoRange,
    DiskFull(String),
    Fatal(String),
}

impl From<Attempt> for JobError {
    fn from(a: Attempt) -> Self {
        match a {
            Attempt::Stop => JobError::Stopped,
            Attempt::NoRange => JobError::NoRange,
            Attempt::DiskFull(m) => JobError::DiskFull(m),
            Attempt::Fatal(m) => JobError::Fatal(m),
            Attempt::Retry(m) => JobError::Fatal(m),
        }
    }
}

fn io_fatal(e: std::io::Error) -> Attempt {
    if is_storage_full(&e) {
        Attempt::DiskFull(format!("File error: {e}"))
    } else {
        Attempt::Fatal(format!("File error: {e}"))
    }
}
fn io_job(e: std::io::Error) -> JobError {
    if is_storage_full(&e) {
        JobError::DiskFull(format!("File error: {e}"))
    } else {
        JobError::Fatal(format!("File error: {e}"))
    }
}
fn is_storage_full(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::StorageFull || e.raw_os_error() == Some(112)
}
fn net_err(e: reqwest::Error) -> Attempt {
    if e.is_builder() {
        Attempt::Fatal(format!("Request error: {e}"))
    } else {
        Attempt::Retry(format!("{e}"))
    }
}

// --------------------------------------------------------------------------- //
// Speed tracking + global rate limiting
// --------------------------------------------------------------------------- //
struct SpeedInner {
    total: u64,
    last_write: Instant,
    samples: VecDeque<(Instant, u64)>,
}

/// Sliding-window (4 s) throughput in bytes/s.
pub struct SpeedTracker {
    inner: Mutex<SpeedInner>,
}

impl SpeedTracker {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            inner: Mutex::new(SpeedInner {
                total: 0,
                last_write: now,
                samples: VecDeque::from([(now, 0)]),
            }),
        }
    }
    fn reset(&self) {
        let now = Instant::now();
        let mut s = lk(&self.inner);
        s.total = 0;
        s.last_write = now;
        s.samples = VecDeque::from([(now, 0)]);
    }
    fn record(&self, n: u64) {
        let now = Instant::now();
        let mut s = lk(&self.inner);
        s.total += n;
        s.last_write = now;
        let total = s.total;
        if now.duration_since(s.samples.back().map(|x| x.0).unwrap_or(now)).as_secs_f64() >= 0.2 {
            s.samples.push_back((now, total));
        }
    }
    fn speed(&self) -> f64 {
        let now = Instant::now();
        let mut s = lk(&self.inner);
        if now.duration_since(s.last_write).as_secs_f64() > 2.0 {
            return 0.0; // stalled
        }
        let cutoff = now.checked_sub(Duration::from_secs(4)).unwrap_or(now);
        while s.samples.len() > 1 && s.samples[1].0 <= cutoff {
            s.samples.pop_front();
        }
        let (t0, b0) = s.samples[0];
        (s.total - b0) as f64 / now.duration_since(t0).as_secs_f64().max(0.5)
    }
}

struct Bucket {
    rate: f64,
    tokens: f64,
    stamp: Instant,
    generation: u64,
}

/// Token bucket shared by every connection (bytes/second). 0 = unlimited.
/// Each caller books its bytes up front and sleeps for the resulting debt, so total
/// throughput converges on `rate` however many connections are open.
pub struct RateLimiter {
    bucket: Mutex<Bucket>,
    notify: tokio::sync::Notify,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            bucket: Mutex::new(Bucket {
                rate: bytes_per_sec as f64,
                tokens: 0.0,
                stamp: Instant::now(),
                generation: 0,
            }),
            notify: tokio::sync::Notify::new(),
        }
    }
    pub fn set_rate(&self, bytes_per_sec: u64) {
        {
            let mut b = lk(&self.bucket);
            b.rate = bytes_per_sec as f64;
            b.tokens = 0.0;
            b.stamp = Instant::now();
            b.generation = b.generation.wrapping_add(1);
        }
        self.notify.notify_waiters();
    }
    pub fn rate(&self) -> u64 {
        lk(&self.bucket).rate as u64
    }
    pub async fn acquire(&self, nbytes: u64) {
        if nbytes == 0 {
            return;
        }
        let (wait, gen) = {
            let mut b = lk(&self.bucket);
            if b.rate <= 0.0 {
                return;
            }
            let now = Instant::now();
            let burst = (b.rate * 0.25).max(READ_BUFFER); // smooth pacing without large post-idle bursts
            b.tokens = (b.tokens + now.duration_since(b.stamp).as_secs_f64() * b.rate).min(burst)
                - nbytes as f64;
            b.stamp = now;
            let wait = (b.tokens < 0.0).then(|| Duration::from_secs_f64(-b.tokens / b.rate));
            (wait, b.generation)
        };
        if let Some(w) = wait {
            let sleep = tokio::time::sleep(w);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    _ = &mut sleep => break,
                    _ = self.notify.notified() => {
                        let b = lk(&self.bucket);
                        if b.rate <= 0.0 || b.generation != gen {
                            break;
                        }
                    }
                }
            }
        }
    }
}

// --------------------------------------------------------------------------- //
// Small helpers
// --------------------------------------------------------------------------- //
fn sanitize(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = last
        .chars()
        .map(|c| if "<>:\"|?*".contains(c) || (c as u32) < 0x20 { '_' } else { c })
        .collect();
    cleaned.trim_matches(|c| c == ' ' || c == '.').to_string()
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn filename_from_headers(h: &HeaderMap) -> Option<String> {
    let cd = h.get(CONTENT_DISPOSITION)?.to_str().ok()?;
    let lower = cd.to_ascii_lowercase();
    if let Some(i) = lower.find("filename*=") {
        let rest = cd[i + 10..].trim_start();
        let value = rest.split(';').next().unwrap_or("").trim().trim_matches('"');
        // RFC 5987:  charset'lang'percent-encoded
        let encoded = value.splitn(3, '\'').nth(2).unwrap_or(value);
        let name = sanitize(&pct_decode(encoded));
        if !name.is_empty() {
            return Some(name);
        }
    }
    if let Some(i) = lower.find("filename=") {
        let rest = cd[i + 9..].trim_start();
        let value = rest.split(';').next().unwrap_or("").trim().trim_matches('"');
        let name = sanitize(value);
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

fn filename_from_url(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    let last = u.path_segments()?.filter(|s| !s.is_empty()).last()?.to_string();
    let name = sanitize(&pct_decode(&last));
    (!name.is_empty()).then_some(name)
}

/// `output` may be None, a directory, or a full file path -> (directory, forced file name).
fn split_output(output: Option<&Path>, default_dir: &Path) -> (PathBuf, Option<String>) {
    let Some(out) = output else { return (default_dir.to_path_buf(), None) };
    let mut p = out.to_path_buf();
    if p.is_relative() {
        p = std::env::current_dir().unwrap_or_default().join(p);
    }
    let s = out.to_string_lossy();
    if p.is_dir() || s.ends_with('/') || s.ends_with('\\') {
        return (p, None);
    }
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
    (p.parent().map(Path::to_path_buf).unwrap_or(p), name)
}

fn discard(paths: &[Option<&Path>]) {
    for p in paths.iter().flatten() {
        let _ = fs::remove_file(p);
    }
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut name = p.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(suffix);
    p.with_file_name(name)
}

fn backoff_delay(attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(10) as i32;
    let base = (BACKOFF_BASE * 2f64.powi(exponent)).min(BACKOFF_MAX);
    let jitter = (SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_millis()).unwrap_or(0) % 500) as f64 / 1000.0;
    Duration::from_secs_f64(base + jitter)
}

fn new_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:08x}", ((nanos as u64) ^ (COUNTER.fetch_add(1, Relaxed) << 20)) & 0xffff_ffff)
}

fn check_status(resp: &reqwest::Response, ranged: bool) -> Result<(), Attempt> {
    let s = resp.status().as_u16();
    if ranged && s == 200 {
        return Err(Attempt::NoRange);
    }
    if matches!(s, 408 | 425 | 429 | 500 | 502 | 503 | 504) {
        return Err(Attempt::Retry(format!("HTTP {s}")));
    }
    if s >= 400 {
        return Err(Attempt::Fatal(format!(
            "HTTP {s} {}",
            resp.status().canonical_reason().unwrap_or("")
        )));
    }
    Ok(())
}

fn parse_range_start(cr: &str) -> Option<u64> {
    // "bytes 100-199/1000"
    cr.trim().strip_prefix("bytes")?.trim().split('-').next()?.trim().parse().ok()
}

fn parse_range_total(cr: &str) -> Option<u64> {
    cr.rsplit('/').next()?.trim().parse().ok()
}

// --------------------------------------------------------------------------- //
// Server probing
// --------------------------------------------------------------------------- //
#[derive(Debug, Clone)]
struct ServerInfo {
    size: Option<u64>,
    accepts_ranges: bool,
    filename: Option<String>,
    final_url: String,
    etag: Option<String>,
    last_modified: Option<String>,
}

fn info_from(resp: &reqwest::Response) -> ServerInfo {
    let h = resp.headers();
    let text = |name: HeaderName| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    ServerInfo {
        // NB: Response::content_length() is 0 for HEAD, so read the header ourselves.
        size: text(CONTENT_LENGTH).and_then(|v| v.trim().parse().ok()),
        accepts_ranges: text(ACCEPT_RANGES).map(|v| v.to_ascii_lowercase().contains("bytes")).unwrap_or(false),
        filename: filename_from_headers(h),
        final_url: resp.url().to_string(),
        etag: text(ETAG),
        last_modified: text(LAST_MODIFIED),
    }
}

/// GET with `Range: bytes=0-0` (used when HEAD is refused, or HEAD gave no usable file name).
async fn probe_get(client: &reqwest::Client, url: &str, headers: &HeaderMap) -> Result<ServerInfo> {
    let resp = client.get(url).headers(headers.clone()).header(RANGE, "bytes=0-0").send().await?;
    let status = resp.status();
    if status.as_u16() >= 400 {
        return Err(anyhow!("Server returned HTTP {} {}", status.as_u16(), status.canonical_reason().unwrap_or("")));
    }
    let mut info = info_from(&resp);
    if status.as_u16() == 206 {
        info.size = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).and_then(parse_range_total);
        info.accepts_ranges = info.size.is_some();
    } else {
        info.accepts_ranges = false;
    }
    Ok(info)
}

/// HEAD first; if the server refuses HEAD, GET with `Range: bytes=0-0`. When HEAD works but gives
/// neither a `Content-Disposition` name nor a URL file name with an extension (token / redirect
/// style links), the ranged GET is also tried, only to read the real file name.
async fn probe(client: &reqwest::Client, url: &str, headers: &HeaderMap) -> Result<ServerInfo> {
    let mut head_info = None;
    if let Ok(resp) = client.head(url).headers(headers.clone()).send().await {
        if resp.status().as_u16() < 400 {
            let info = info_from(&resp);
            let url_name_ok = filename_from_url(&info.final_url).map(|n| Path::new(&n).extension().is_some()).unwrap_or(false);
            if (info.filename.is_some() || url_name_ok) && info.size.is_some() {
                return Ok(info);
            }
            head_info = Some(info);
        }
    }
    match (head_info, probe_get(client, url, headers).await) {
        (Some(mut h), Ok(g)) => {
            if h.filename.is_none() {
                h.filename = g.filename;
            }
            if h.size.is_none() {
                h.size = g.size;
            }
            Ok(h)
        }
        (Some(h), Err(_)) => Ok(h),
        (None, Ok(g)) => Ok(g),
        (None, Err(e)) => Err(e),
    }
}

// --------------------------------------------------------------------------- //
// Persistent per-download state (<file>.meta.json, same schema as engine.py)
// --------------------------------------------------------------------------- //
struct ChunkState {
    index: usize,
    start: u64,
    end: u64,
    pos: AtomicU64,
}

impl ChunkState {
    fn pos(&self) -> u64 {
        self.pos.load(Relaxed)
    }
    fn downloaded(&self) -> u64 {
        self.pos().saturating_sub(self.start).min(self.end - self.start + 1)
    }
    fn snapshot(&self) -> ChunkSnapshot {
        ChunkSnapshot { index: self.index, start: self.start, end: self.end, pos: self.pos() }
    }
}

fn split_chunks(size: u64, n: usize) -> Vec<Arc<ChunkState>> {
    let n = (n as u64).clamp(1, size.max(1));
    let step = size.div_ceil(n);
    let mut out = Vec::new();
    for i in 0..n {
        let start = i * step;
        if start >= size {
            break;
        }
        out.push(Arc::new(ChunkState {
            index: i as usize,
            start,
            end: (start + step - 1).min(size - 1),
            pos: AtomicU64::new(start),
        }));
    }
    out
}

#[derive(Serialize, Deserialize)]
struct MetaChunk {
    index: usize,
    start: u64,
    end: u64,
    pos: u64,
}

#[derive(Serialize, Deserialize)]
struct MetaFile {
    version: u32,
    url: String,
    size: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    chunks: Vec<MetaChunk>,
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = with_suffix(path, ".tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path) // replaces an existing file on Windows too
}

fn chunks_valid(chunks: &[MetaChunk], size: u64) -> bool {
    if chunks.is_empty() {
        return false;
    }
    let mut sorted: Vec<&MetaChunk> = chunks.iter().collect();
    sorted.sort_by_key(|c| c.start);
    let mut expected = 0;
    for c in sorted {
        if c.start != expected || c.end < c.start || !(c.start <= c.pos && c.pos <= c.end + 1) {
            return false;
        }
        expected = c.end + 1;
    }
    expected == size
}

/// -> (saved chunk table, note). `None` means: start fresh.
fn load_state(url: &str, info: &ServerInfo, part: &Path, meta: &Path) -> (Option<Vec<Arc<ChunkState>>>, Option<String>) {
    let (has_part, has_meta) = (part.exists(), meta.exists());
    if !has_part && !has_meta {
        return (None, None);
    }
    let reject = |why: &str| (None, Some(format!("Saved progress discarded: {why}. Restarting.")));
    if !(has_part && has_meta) {
        return reject("the .part and .meta.json files are not both present");
    }
    let data: MetaFile = match fs::read_to_string(meta).ok().and_then(|s| serde_json::from_str(&s).ok()) {
        Some(d) => d,
        None => return reject("saved progress file is unreadable"),
    };
    if data.version != META_VERSION {
        return reject("unknown progress file version");
    }
    if data.url != url {
        return reject("saved progress belongs to a different URL");
    }
    let Some(size) = info.size else { return reject("server did not report a size") };
    if data.size != size {
        return reject(&format!("file size changed on the server ({} -> {} bytes)", data.size, size));
    }
    if matches!((&data.etag, &info.etag), (Some(a), Some(b)) if a != b) {
        return reject("the server's ETag changed");
    }
    if matches!((&data.last_modified, &info.last_modified), (Some(a), Some(b)) if a != b) {
        return reject("the server's Last-Modified changed");
    }
    match fs::metadata(part) {
        Ok(m) if m.len() == size => {}
        Ok(_) => return reject("the .part file has the wrong size"),
        Err(_) => return reject("the .part file can't be read"),
    }
    if !chunks_valid(&data.chunks, size) {
        return reject("saved chunk table is inconsistent");
    }
    let note = if (data.etag.is_some() && info.etag.is_some())
        || (data.last_modified.is_some() && info.last_modified.is_some())
    {
        None
    } else {
        Some("Server gives no ETag/Last-Modified; resumed after a file-size check only.".to_string())
    };
    let chunks = data
        .chunks
        .iter()
        .map(|c| Arc::new(ChunkState { index: c.index, start: c.start, end: c.end, pos: AtomicU64::new(c.pos) }))
        .collect();
    (Some(chunks), note)
}

// --------------------------------------------------------------------------- //
// Archive extraction (blocking code, always run on a blocking thread)
// --------------------------------------------------------------------------- //
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveKind {
    Zip,
    External, // .rar / .7z through WinRAR or 7-Zip
}

fn archive_kind(p: &Path) -> Option<ArchiveKind> {
    match p.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "zip" => Some(ArchiveKind::Zip),
        "rar" | "7z" => Some(ArchiveKind::External),
        _ => None,
    }
}

fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        for n in names {
            let cand = dir.join(n);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// `7z.exe` on PATH, else the default 7-Zip install folders.
pub fn find_7z() -> Option<PathBuf> {
    find_on_path(&["7z.exe", "7z", "7za.exe", "7za"])
        .or_else(|| SEVENZIP_FALLBACKS.iter().map(PathBuf::from).find(|p| p.is_file()))
}

/// `WinRAR.exe` on PATH, else the default WinRAR install folders.
pub fn find_winrar() -> Option<PathBuf> {
    find_on_path(&["WinRAR.exe", "WinRAR"])
        .or_else(|| WINRAR_FALLBACKS.iter().map(PathBuf::from).find(|p| p.is_file()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtractorKind {
    WinRar,
    SevenZip,
}

impl ExtractorKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::WinRar => "WinRAR",
            Self::SevenZip => "7-Zip",
        }
    }
}

/// User preference stored in the library's `ui` map as "auto" / "winrar" / "sevenzip".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtractorPref {
    /// Prefer WinRAR, use 7-Zip when WinRAR is missing.
    #[default]
    Auto,
    WinRar,
    SevenZip,
}

impl ExtractorPref {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "winrar" => Self::WinRar,
            "sevenzip" | "7zip" | "7-zip" => Self::SevenZip,
            _ => Self::Auto,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::WinRar => "winrar",
            Self::SevenZip => "sevenzip",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Extractor {
    pub kind: ExtractorKind,
    pub path: PathBuf,
}

/// What the UI needs: what is installed, what the user asked for, what would run right now.
#[derive(Debug, Clone, Serialize)]
pub struct ExtractorInfo {
    pub winrar: Option<PathBuf>,
    pub sevenzip: Option<PathBuf>,
    pub preference: ExtractorPref,
    pub selected: Option<ExtractorKind>,
    /// The explicitly preferred tool is missing and the other one is used instead.
    pub fell_back: bool,
}

fn detect_extractors() -> (Option<PathBuf>, Option<PathBuf>) {
    (find_winrar(), find_7z())
}

/// -> (tool to run, whether we fell back from an explicit preference).
fn pick_extractor(pref: ExtractorPref, winrar: Option<PathBuf>, sevenzip: Option<PathBuf>) -> (Option<Extractor>, bool) {
    let fell_back = match pref {
        ExtractorPref::Auto => false,
        ExtractorPref::WinRar => winrar.is_none() && sevenzip.is_some(),
        ExtractorPref::SevenZip => sevenzip.is_none() && winrar.is_some(),
    };
    let w = winrar.map(|path| Extractor { kind: ExtractorKind::WinRar, path });
    let z = sevenzip.map(|path| Extractor { kind: ExtractorKind::SevenZip, path });
    let chosen = match pref {
        ExtractorPref::SevenZip => z.or(w),
        _ => w.or(z), // Auto and WinRar: WinRAR first
    };
    (chosen, fell_back)
}

fn choose_extractor(inner: &Inner) -> (Option<Extractor>, bool) {
    let (w, z) = lk(&inner.extractors).clone();
    let pref = *lk(&inner.extractor_pref);
    pick_extractor(pref, w, z)
}

fn extractor_info(inner: &Inner) -> ExtractorInfo {
    let (w, z) = lk(&inner.extractors).clone();
    let preference = *lk(&inner.extractor_pref);
    let (chosen, fell_back) = pick_extractor(preference, w.clone(), z.clone());
    ExtractorInfo { winrar: w, sevenzip: z, preference, selected: chosen.map(|x| x.kind), fell_back }
}

/// WinRAR only accepts a destination directory that ends with a path separator.
fn with_trailing_sep(dest: &Path) -> String {
    let mut s = dest.to_string_lossy().into_owned();
    if !s.ends_with(['\\', '/']) {
        s.push(std::path::MAIN_SEPARATOR);
    }
    s
}

/// WinRAR:  `x -y -o+ <archive> <dest\>`      7-Zip:  `x -y -o<dest> <archive>` (+ quiet / progress flags)
fn extract_args(kind: ExtractorKind, archive: &Path, dest: &Path) -> Vec<OsString> {
    match kind {
        ExtractorKind::WinRar => vec![
            "x".into(),
            "-y".into(),
            "-o+".into(), // overwrite existing files without asking
            archive.as_os_str().to_os_string(),
            with_trailing_sep(dest).into(),
        ],
        ExtractorKind::SevenZip => {
            let mut out = OsString::from("-o");
            out.push(dest.as_os_str());
            vec!["x".into(), "-y".into(), "-bso0".into(), "-bsp1".into(), out, archive.as_os_str().to_os_string()]
        }
    }
}

fn winrar_exit(code: Option<i32>) -> &'static str {
    match code {
        Some(2) => "fatal error",
        Some(3) => "CRC error (damaged archive or wrong password)",
        Some(4) => "archive is locked",
        Some(5) => "write error (disk full or no permission)",
        Some(6) => "cannot open the archive",
        Some(7) => "bad command line",
        Some(8) => "not enough memory",
        Some(9) => "cannot create the destination folder",
        Some(10) => "no files to extract",
        Some(11) => "wrong password",
        Some(255) => "stopped by the user",
        _ => "unknown error",
    }
}

enum ExtractErr {
    Stopped,
    Msg(String),
}
impl From<std::io::Error> for ExtractErr {
    fn from(e: std::io::Error) -> Self {
        ExtractErr::Msg(e.to_string())
    }
}
impl From<zip::result::ZipError> for ExtractErr {
    fn from(e: zip::result::ZipError) -> Self {
        ExtractErr::Msg(e.to_string())
    }
}

fn extract_zip(job: &Job, archive: &Path, dest: &Path) -> Result<bool, ExtractErr> {
    fs::create_dir_all(dest)?;
    let mut zf = zip::ZipArchive::new(File::open(archive)?)?;
    let mut total = 0u64;
    for i in 0..zf.len() {
        total += zf.by_index(i)?.size();
    }
    let total = total.max(1);
    let mut done = 0u64;
    let mut buf = vec![0u8; 1024 * 1024];
    for i in 0..zf.len() {
        if job.extract_stop.load(Relaxed) {
            return Err(ExtractErr::Stopped);
        }
        let mut entry = zf.by_index(i)?;
        // enclosed_name() rejects absolute paths and `..` (zip-slip)
        let Some(rel) = entry.enclosed_name() else {
            return Err(ExtractErr::Msg(format!("unsafe path in archive: {}", entry.name())));
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut w = File::create(&out)?;
        loop {
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if job.extract_stop.load(Relaxed) {
                return Err(ExtractErr::Stopped);
            }
            w.write_all(&buf[..n])?;
            done += n as u64;
            job.extract_milli.store((done * 1000 / total).min(1000), Relaxed);
        }
    }
    job.extract_milli.store(1000, Relaxed);
    Ok(true) // a native unzip either succeeds completely or errors out
}

/// Ok(true) = clean (exit code 0); Ok(false) = finished with warnings (exit code 1).
fn extract_external(job: &Job, ex: &Extractor, archive: &Path, dest: &Path) -> Result<bool, ExtractErr> {
    fs::create_dir_all(dest)?;
    let who = ex.kind.label();
    let mut cmd = Command::new(&ex.path);
    cmd.args(extract_args(ex.kind, archive, dest))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW (7-Zip is a console app; WinRAR draws its own window)
    }
    let mut child = cmd.spawn().map_err(|e| ExtractErr::Msg(format!("could not start {who}: {e}")))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    *lk(&job.extract_child) = Some(child); // lets cancel()/shutdown kill it
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let mut buf = [0u8; 256];
    loop {
        let n = stdout.read(&mut buf)?; // returns 0 at EOF (also after kill)
        if n == 0 {
            break;
        }
        if ex.kind != ExtractorKind::SevenZip {
            continue; // WinRAR.exe is a GUI program: nothing to parse
        }
        // 7-Zip prints progress as "  42%" separated by \r / backspaces
        let text = String::from_utf8_lossy(&buf[..n]);
        if let Some(i) = text.rfind('%') {
            let digits: String = text[..i].chars().rev().take_while(|c| c.is_ascii_digit()).collect::<String>().chars().rev().collect();
            if let Ok(p) = digits.parse::<u64>() {
                job.extract_milli.store(p.min(100) * 10, Relaxed);
            }
        }
    }
    let status = lk(&job.extract_child).take().map(|mut c| c.wait());
    let err_text = err_thread.join().unwrap_or_default();
    if job.extract_stop.load(Relaxed) {
        return Err(ExtractErr::Stopped);
    }
    match status {
        // exit code 0 = ok, 1 = non-fatal warning (both tools)
        Some(Ok(st)) if st.code().map(|c| c <= 1).unwrap_or(false) => {
            job.extract_milli.store(1000, Relaxed);
            Ok(st.code() == Some(0))
        }
        Some(Ok(st)) => {
            let code = st.code();
            let detail = if ex.kind == ExtractorKind::WinRar {
                winrar_exit(code).to_string()
            } else {
                err_text.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("no output").trim().to_string()
            };
            Err(ExtractErr::Msg(format!("{who} exited with code {code:?}: {detail}")))
        }
        Some(Err(e)) => Err(ExtractErr::Msg(e.to_string())),
        None => Err(ExtractErr::Stopped),
    }
}

// --------------------------------------------------------------------------- //
// Job
// --------------------------------------------------------------------------- //
struct JobState {
    status: JobStatus,
    filename: String,
    directory: PathBuf,
    forced_name: Option<String>,
    total: Option<u64>,
    final_path: Option<PathBuf>,
    part_path: Option<PathBuf>,
    meta_path: Option<PathBuf>,
    error: Option<String>,
    notice: Option<(String, Instant)>,
    resumable: Option<bool>,
    archive_ready: bool, // archive fully downloaded, not yet unpacked
    summary: String,     // result line shown on the finished download card
    title: String,       // game title shown on the card ("" until detected)
    title_custom: bool,  // the user typed the title: never re-detected
    folder_resolved: bool, // `directory` is already the final game subfolder
    restart: bool,
    chunks: Vec<Arc<ChunkState>>,
    running: bool, // a task currently owns this job
    handle: Option<JoinHandle<()>>,
}

struct Job {
    id: String,
    url: String,
    connections: usize,
    retries: u32,
    extract: bool,
    delete_archive: bool,
    game_folder: bool,
    headers: HashMap<String, String>,
    state: Mutex<JobState>,
    single_bytes: AtomicU64,
    extract_milli: AtomicU64,
    extract_stop: AtomicBool,
    extract_indeterminate: AtomicBool, // WinRAR cannot report progress
    extract_child: Mutex<Option<Child>>,
    speed: SpeedTracker,
    stop_reason: Mutex<Option<Stop>>,
    token: Mutex<CancellationToken>,
    waiting_connections: AtomicUsize,
}

impl Job {
    #[allow(clippy::too_many_arguments)]
    fn new(url: &str, output: Option<&Path>, default_dir: &Path, connections: usize, retries: u32,
           restart: bool, extract: bool, delete_archive: bool, headers: HashMap<String, String>,
           title: Option<&str>, game_folder: bool) -> Self {
        // game_folder: `output` is always a base directory (it may not exist yet), never a file path
        let (directory, forced_name) = if game_folder {
            let base = match output {
                Some(o) if o.is_relative() => std::env::current_dir().unwrap_or_default().join(o),
                Some(o) => o.to_path_buf(),
                None => default_dir.to_path_buf(),
            };
            (base, None)
        } else {
            split_output(output, default_dir)
        };
        let title = title.map(str::trim).filter(|t| !t.is_empty()).map(String::from);
        let filename = forced_name.clone().or_else(|| filename_from_url(url)).unwrap_or_else(|| "download".into());
        Self {
            id: new_id(),
            url: url.to_string(),
            connections: connections.max(1),
            retries,
            extract,
            delete_archive,
            game_folder,
            headers,
            state: Mutex::new(JobState {
                status: JobStatus::Queued,
                filename,
                directory,
                forced_name,
                total: None,
                final_path: None,
                part_path: None,
                meta_path: None,
                error: None,
                notice: None,
                resumable: None,
                archive_ready: false,
                summary: String::new(),
                title_custom: title.is_some(),
                title: title.unwrap_or_default(),
                folder_resolved: false,
                restart,
                chunks: Vec::new(),
                running: false,
                handle: None,
            }),
            single_bytes: AtomicU64::new(0),
            extract_milli: AtomicU64::new(0),
            extract_stop: AtomicBool::new(false),
            extract_indeterminate: AtomicBool::new(false),
            extract_child: Mutex::new(None),
            speed: SpeedTracker::new(),
            stop_reason: Mutex::new(None),
            token: Mutex::new(CancellationToken::new()),
            waiting_connections: AtomicUsize::new(0),
        }
    }

    fn downloaded(&self, st: &JobState) -> u64 {
        if matches!(st.status, JobStatus::Completed | JobStatus::Extracting) {
            if let Some(t) = st.total {
                return t;
            }
        }
        if st.chunks.is_empty() {
            self.single_bytes.load(Relaxed)
        } else {
            st.chunks.iter().map(|c| c.downloaded()).sum()
        }
    }

    fn snapshot(&self) -> JobSnapshot {
        let st = lk(&self.state);
        let downloaded = self.downloaded(&st);
        let progress = if st.status == JobStatus::Extracting {
            if self.extract_indeterminate.load(Relaxed) {
                None // WinRAR is a GUI program: the UI shows an indeterminate bar
            } else {
                Some(self.extract_milli.load(Relaxed) as f64 / 1000.0)
            }
        } else {
            match st.total {
                None => None,
                Some(0) => Some(if st.status == JobStatus::Completed { 1.0 } else { 0.0 }),
                Some(t) => Some((downloaded as f64 / t as f64).min(1.0)),
            }
        };
        let speed = if st.status == JobStatus::Downloading { self.speed.speed() } else { 0.0 };
        let eta = match (st.status, st.total) {
            (JobStatus::Completed, _) => Some(0.0),
            (JobStatus::Downloading, Some(t)) if t > 0 && speed >= 1.0 => {
                Some((t.saturating_sub(downloaded)) as f64 / speed)
            }
            _ => None,
        };
        JobSnapshot {
            id: self.id.clone(),
            url: self.url.clone(),
            status: st.status,
            filename: st.filename.clone(),
            title: st.title.clone(),
            directory: st.directory.to_string_lossy().into_owned(),
            final_path: st.final_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            total_bytes: st.total,
            downloaded_bytes: downloaded,
            progress,
            speed_bps: speed,
            eta_seconds: eta,
            supports_resume: st.resumable,
            extract: self.extract,
            error: st.error.clone(),
            notice: match &st.notice {
                Some((t, exp)) if Instant::now() < *exp => t.clone(),
                _ => String::new(),
            },
            summary: st.summary.clone(),
            chunks: st.chunks.iter().map(|c| c.snapshot()).collect(),
        }
    }

    fn set_notice(&self, text: impl Into<String>, ttl: f64) {
        lk(&self.state).notice = Some((text.into(), Instant::now() + Duration::from_secs_f64(ttl)));
    }

    fn save_meta(&self) {
        let (meta, chunks, total) = {
            let st = lk(&self.state);
            (st.meta_path.clone(), st.chunks.clone(), st.total)
        };
        let (Some(meta), Some(size)) = (meta, total) else { return };
        if chunks.is_empty() {
            return;
        }
        let (mut etag, mut last_modified) = (None, None);
        // etag / last-modified live in the file already written at start; keep them on re-save
        if let Ok(s) = fs::read_to_string(&meta) {
            if let Ok(old) = serde_json::from_str::<MetaFile>(&s) {
                etag = old.etag;
                last_modified = old.last_modified;
            }
        }
        let file = MetaFile {
            version: META_VERSION,
            url: self.url.clone(),
            size,
            etag,
            last_modified,
            chunks: chunks
                .iter()
                .map(|c| MetaChunk { index: c.index, start: c.start, end: c.end, pos: c.pos() })
                .collect(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&file) {
            let _ = write_atomic(&meta, &bytes);
        }
    }

    fn write_meta_initial(&self, info: &ServerInfo) {
        let (meta, chunks, total) = {
            let st = lk(&self.state);
            (st.meta_path.clone(), st.chunks.clone(), st.total)
        };
        let (Some(meta), Some(size)) = (meta, total) else { return };
        let file = MetaFile {
            version: META_VERSION,
            url: self.url.clone(),
            size,
            etag: info.etag.clone(),
            last_modified: info.last_modified.clone(),
            chunks: chunks
                .iter()
                .map(|c| MetaChunk { index: c.index, start: c.start, end: c.end, pos: c.pos() })
                .collect(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&file) {
            let _ = write_atomic(&meta, &bytes);
        }
    }

    fn discard_files(&self) {
        let st = lk(&self.state);
        discard(&[st.part_path.as_deref(), st.meta_path.as_deref()]);
    }

    /// After a cancel: drop the game subfolder we created, but only if nothing is left in it.
    fn remove_empty_game_folder(&self) {
        let st = lk(&self.state);
        if self.game_folder && st.folder_resolved {
            let _ = fs::remove_dir(&st.directory); // fails (harmlessly) when not empty
        }
    }

    /// Keep + flush resumable progress; otherwise remove the useless .part file.
    fn persist_state(&self) {
        let keep = {
            let st = lk(&self.state);
            st.resumable == Some(true) && !st.chunks.is_empty() && self.downloaded(&st) > 0
        };
        if keep {
            self.save_meta();
        } else {
            self.discard_files();
        }
    }

    fn to_record(&self) -> JobRecord {
        let st = lk(&self.state);
        JobRecord {
            url: self.url.clone(),
            directory: st.directory.to_string_lossy().into_owned(),
            forced_name: st.forced_name.clone(),
            filename: st.filename.clone(),
            title: st.title.clone(),
            title_custom: st.title_custom,
            game_folder: self.game_folder,
            folder_resolved: st.folder_resolved,
            connections: self.connections,
            retries: self.retries,
            status: st.status,
            total_bytes: st.total,
            downloaded_bytes: self.downloaded(&st),
            extract: self.extract,
            delete_archive: self.delete_archive,
            summary: st.summary.clone(),
            archive_ready: st.archive_ready,
            final_path: st.final_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            headers: self.headers.clone(),
            error: st.error.clone(),
        }
    }
}

// --------------------------------------------------------------------------- //
// Queue file (artemis_queue.json, same schema as the Python engine)
// --------------------------------------------------------------------------- //
#[derive(Serialize, Deserialize)]
struct JobRecord {
    url: String,
    directory: String,
    #[serde(default)]
    forced_name: Option<String>,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    title_custom: bool,
    #[serde(default)]
    game_folder: bool,
    #[serde(default)]
    folder_resolved: bool,
    #[serde(default = "default_connections")]
    connections: usize,
    #[serde(default = "default_retries")]
    retries: u32,
    #[serde(default = "paused")]
    status: JobStatus,
    #[serde(default)]
    total_bytes: Option<u64>,
    #[serde(default)]
    downloaded_bytes: u64,
    #[serde(default)]
    extract: bool,
    #[serde(default)]
    archive_ready: bool,
    #[serde(default)]
    delete_archive: bool,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    final_path: Option<String>,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    error: Option<String>,
}
fn default_connections() -> usize {
    DEFAULT_CONNECTIONS
}
fn default_retries() -> u32 {
    DEFAULT_RETRIES
}
fn paused() -> JobStatus {
    JobStatus::Paused
}

#[derive(Serialize, Deserialize)]
struct QueueFile {
    version: u32,
    jobs: Vec<JobRecord>,
}

// --------------------------------------------------------------------------- //
// Manager internals
// --------------------------------------------------------------------------- //
struct Inner {
    default_dir: Mutex<PathBuf>,
    jobs: Mutex<Vec<Arc<Job>>>,
    max_concurrent: AtomicUsize,
    limiter: RateLimiter,
    client: reqwest::Client,
    queue_file: Option<PathBuf>,
    save_lock: Mutex<()>,
    events: broadcast::Sender<Event>,
    closed: AtomicBool,
    runtime: tokio::runtime::Handle,
    autosave: Mutex<Option<JoinHandle<()>>>,
    /// (WinRAR, 7-Zip) paths found at startup / by `refresh_extractors`.
    extractors: Mutex<(Option<PathBuf>, Option<PathBuf>)>,
    extractor_pref: Mutex<ExtractorPref>,
    /// Serialises game-folder name picking so two jobs never claim the same folder.
    folder_lock: Mutex<()>,
}

fn find_job(inner: &Inner, id: &str) -> Option<Arc<Job>> {
    lk(&inner.jobs).iter().find(|j| j.id == id).cloned()
}

fn save_queue(inner: &Inner) {
    let Some(path) = &inner.queue_file else { return };
    let jobs = lk(&inner.jobs).clone();
    let records: Vec<JobRecord> = jobs
        .iter()
        .map(|j| j.to_record())
        .filter(|r| r.status != JobStatus::Cancelled)
        .collect();
    let _guard = lk(&inner.save_lock);
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&QueueFile { version: QUEUE_VERSION, jobs: records }) {
        let _ = write_atomic(path, &bytes);
    }
}

fn set_status(inner: &Arc<Inner>, job: &Arc<Job>, new: JobStatus) {
    {
        let mut st = lk(&job.state);
        if st.status == new {
            return;
        }
        st.status = new;
    }
    let _ = inner.events.send(Event::Status { id: job.id.clone(), status: new });
    save_queue(inner);
    if new == JobStatus::Extracting {
        pump(inner); // extraction doesn't occupy a download slot
    }
}

/// Start queued jobs while there are free slots.
fn pump(inner: &Arc<Inner>) {
    if inner.closed.load(Relaxed) {
        return;
    }
    let jobs = lk(&inner.jobs).clone();
    let mut running = jobs
        .iter()
        .filter(|j| {
            let st = lk(&j.state);
            st.running && st.status != JobStatus::Extracting
        })
        .count();
    let max = inner.max_concurrent.load(Relaxed).max(1);
    for job in jobs {
        if running >= max {
            break;
        }
        let start = {
            let mut st = lk(&job.state);
            if st.status == JobStatus::Queued && !st.running {
                st.running = true;
                true
            } else {
                false
            }
        };
        if start {
            spawn_job(inner, &job);
            running += 1;
        }
    }
}

fn spawn_job(inner: &Arc<Inner>, job: &Arc<Job>) {
    let token = CancellationToken::new();
    *lk(&job.token) = token.clone();
    *lk(&job.stop_reason) = None;
    job.waiting_connections.store(0, Relaxed);
    let (i, j) = (inner.clone(), job.clone());
    let handle = inner.runtime.spawn(async move {
        run_job(&i, &j, token).await;
        lk(&j.state).running = false;
        pump(&i);
    });
    lk(&job.state).handle = Some(handle);
}

struct Ctx {
    inner: Arc<Inner>,
    job: Arc<Job>,
    token: CancellationToken,
}

impl Ctx {
    fn status(&self, s: JobStatus) {
        set_status(&self.inner, &self.job, s);
    }
    fn client(&self) -> &reqwest::Client {
        &self.inner.client
    }
    fn hdrs(&self) -> HeaderMap {
        build_headers(&self.job.headers)
    }
    /// Sleep that wakes up immediately on pause / cancel.
    async fn sleep(&self, d: Duration) -> Result<(), Attempt> {
        tokio::select! {
            _ = self.token.cancelled() => Err(Attempt::Stop),
            _ = tokio::time::sleep(d) => Ok(()),
        }
    }
}

fn build_headers(map: &HashMap<String, String>) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in map {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.trim().as_bytes()), HeaderValue::from_str(v.trim())) {
            h.insert(name, val);
        }
    }
    h
}

async fn run_job(inner: &Arc<Inner>, job: &Arc<Job>, token: CancellationToken) {
    let cx = Ctx { inner: inner.clone(), job: job.clone(), token };
    match execute(&cx).await {
        Ok(()) => {}
        Err(JobError::Stopped) => {
            let reason = (*lk(&job.stop_reason)).unwrap_or(Stop::Shutdown);
            if reason == Stop::Cancel {
                job.discard_files();
                job.remove_empty_game_folder();
                cx.status(JobStatus::Cancelled);
            } else {
                if lk(&job.state).status != JobStatus::Extracting {
                    job.persist_state();
                }
                cx.status(JobStatus::Paused);
            }
        }
        Err(JobError::Fatal(msg)) => fail(&cx, msg),
        Err(JobError::NoRange) => fail(&cx, "server stopped supporting range requests".into()),
        Err(JobError::DiskFull(msg)) => {
            let mut st = lk(&job.state);
            st.error = Some(format!(
                "Disk is full. Free up space, then click Resume. {msg}"
            ));
            drop(st);
            job.persist_state();
            cx.status(JobStatus::PausedDiskFull);
        }
    }
}

fn fail(cx: &Ctx, msg: String) {
    lk(&cx.job.state).error = Some(msg.clone());
    cx.job.persist_state();
    cx.status(JobStatus::Failed);
    let _ = cx.inner.events.send(Event::Failed { id: cx.job.id.clone(), url: cx.job.url.clone(), error: msg });
}

async fn execute(cx: &Ctx) -> Result<(), JobError> {
    let job = &cx.job;
    lk(&job.state).error = None;

    // Archive downloaded earlier (restored / retried extraction): skip the network entirely.
    let ready = {
        let mut st = lk(&job.state);
        if st.archive_ready {
            let p = st.directory.join(&st.filename);
            if p.is_file() {
                st.final_path = Some(p.clone());
                Some(p)
            } else {
                st.archive_ready = false;
                None
            }
        } else {
            None
        }
    };
    if let Some(p) = ready {
        return finish(cx, p).await;
    }

    cx.status(JobStatus::Probing);
    let headers = cx.hdrs();
    let info = tokio::select! {
        _ = cx.token.cancelled() => return Err(JobError::Stopped),
        r = probe(cx.client(), &job.url, &headers) => r.map_err(|e| JobError::Fatal(format!("Network error: {e:#}")))?,
    };

    let (mut directory, forced) = {
        let st = lk(&job.state);
        (st.directory.clone(), st.forced_name.clone())
    };
    tokio::fs::create_dir_all(&directory).await.map_err(io_job)?;
    let filename = forced
        .or(info.filename.clone())
        .or_else(|| filename_from_url(&info.final_url))
        .unwrap_or_else(|| lk(&job.state).filename.clone());
    // Game title for the card, and the game-named subfolder inside the base directory.
    let (need_title, need_folder) = {
        let st = lk(&job.state);
        (st.title.is_empty(), job.game_folder && !st.folder_resolved)
    };
    if need_title {
        let t = detect_title(&filename, &job.url);
        lk(&job.state).title = t;
    }
    if need_folder {
        let title = lk(&job.state).title.clone();
        directory = resolve_game_folder(&cx.inner, job, &directory, &title).map_err(io_job)?;
        save_queue(&cx.inner); // persist title + folder right away
    }
    let final_path = directory.join(&filename);
    if path_conflict(&cx.inner, job, &final_path) {
        return Err(JobError::Fatal(format!("{filename} is already being downloaded to this folder")));
    }
    let part = with_suffix(&final_path, ".part");
    let meta = with_suffix(&final_path, ".meta.json");
    let use_ranges = info.accepts_ranges && info.size.map(|s| s > 0).unwrap_or(false);
    let restart = {
        let mut st = lk(&job.state);
        st.filename = filename.clone();
        st.final_path = Some(final_path.clone());
        st.part_path = Some(part.clone());
        st.meta_path = Some(meta.clone());
        st.total = info.size;
        st.resumable = Some(use_ranges);
        std::mem::take(&mut st.restart) // only applies to the first run
    };

    if use_ranges {
        let size = info.size.unwrap_or(0);
        let mut chunks = None;
        if restart {
            discard(&[Some(&part), Some(&meta)]);
        } else {
            let (loaded, note) = load_state(&job.url, &info, &part, &meta);
            if let Some(n) = note {
                job.set_notice(n, 12.0);
            }
            chunks = loaded;
        }
        let chunks = match chunks {
            Some(c) => {
                let done: u64 = c.iter().map(|x| x.downloaded()).sum();
                if done > 0 {
                    job.set_notice(format!("Resuming from {:.0}%", done as f64 * 100.0 / size as f64), 6.0);
                }
                lk(&job.state).chunks = c.clone();
                c
            }
            None => {
                discard(&[Some(&meta)]);
                let c = split_chunks(size, job.connections);
                let f = File::create(&part).map_err(io_job)?; // pre-allocate
                f.set_len(size).map_err(io_job)?;
                lk(&job.state).chunks = c.clone();
                job.write_meta_initial(&info); // resumable from the very first byte
                c
            }
        };
        let _ = chunks;
    } else {
        job.single_bytes.store(0, Relaxed);
        lk(&job.state).chunks.clear();
        discard(&[Some(&meta)]);
    }

    job.speed.reset();
    cx.status(JobStatus::Downloading);

    if use_ranges {
        match download_ranged(cx, &info.final_url, &part).await {
            Err(JobError::NoRange) => {
                job.set_notice("Server ignored range requests - using one connection.", 10.0);
                {
                    let mut st = lk(&job.state);
                    st.resumable = Some(false);
                    st.chunks.clear();
                }
                discard(&[Some(&meta)]);
                job.single_bytes.store(0, Relaxed);
                job.speed.reset();
                download_single(cx, &info.final_url, &part).await?;
            }
            other => other?,
        }
    } else {
        download_single(cx, &info.final_url, &part).await?;
    }

    let actual = tokio::fs::metadata(&part).await.map_err(io_job)?.len();
    let (total, pending) = {
        let st = lk(&job.state);
        (st.total, st.chunks.iter().any(|c| c.pos() <= c.end))
    };
    if let Some(t) = total {
        if actual != t {
            lk(&job.state).resumable = Some(false); // corrupt -> don't keep it
            return Err(JobError::Fatal(format!("Size mismatch: expected {t}, got {actual}")));
        }
    }
    if pending {
        return Err(JobError::Fatal("Some chunks are incomplete".into()));
    }
    tokio::fs::rename(&part, &final_path).await.map_err(io_job)?;
    discard(&[Some(&meta)]);
    {
        let mut st = lk(&job.state);
        st.total = Some(actual);
        st.chunks.clear();
    }
    job.single_bytes.store(actual, Relaxed);
    finish(cx, final_path).await
}

fn path_conflict(inner: &Inner, me: &Arc<Job>, final_path: &Path) -> bool {
    let busy = [
        JobStatus::Probing,
        JobStatus::Downloading,
        JobStatus::WaitingNetwork,
        JobStatus::Extracting,
        JobStatus::Paused,
        JobStatus::PausedDiskFull,
        JobStatus::Failed,
    ];
    lk(&inner.jobs).iter().any(|j| {
        if Arc::ptr_eq(j, me) {
            return false;
        }
        let st = lk(&j.state);
        st.final_path.as_deref() == Some(final_path) && busy.contains(&st.status)
    })
}

// ---- game title + subfolder ------------------------------------------------------- //
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Game title -> a single, Windows-safe folder name.
fn safe_folder_name(title: &str) -> String {
    let spaced: String = title
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || (c as u32) < 0x20 { ' ' } else { c })
        .collect();
    let joined = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut name: String = joined.trim_matches(|c| c == ' ' || c == '.').chars().take(80).collect();
    name = name.trim_matches(|c| c == ' ' || c == '.').to_string();
    if name.is_empty() {
        return "Download".into();
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED_NAMES.contains(&stem.as_str()) {
        name.push('_');
    }
    name
}

/// Clean game title from the real archive file name; falls back to the original URL's name.
fn detect_title(filename: &str, url: &str) -> String {
    let t = library::infer_game_name(filename);
    if !t.trim().is_empty() {
        return t;
    }
    filename_from_url(url)
        .map(|n| library::infer_game_name(&n))
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "Download".into())
}

/// What a URL turns out to be, before any download starts (drives the "Download from a URL" dialog).
#[derive(Debug, Clone, Serialize)]
pub struct UrlProbe {
    /// Clean game title, e.g. `Cyberpunk 2077`.
    pub title: String,
    /// Real file name from `Content-Disposition` / the redirected URL, e.g. `Cyberpunk.2077.v2.1.Repack.rar`.
    pub filename: String,
    /// Windows-safe subfolder name for that title (what `game_folder` downloads will use).
    pub folder: String,
    /// Download size from the server, when its headers expose it.
    pub content_length_bytes: Option<u64>,
}

/// Same HEAD / ranged-GET probe the downloader uses, plus the title cleaner. Nothing is written to disk.
pub async fn probe_game_info(url: &str, headers: &HashMap<String, String>) -> Result<UrlProbe> {
    let url = url.trim();
    match reqwest::Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some() => {}
        _ => return Err(anyhow!("not a valid http(s) URL")),
    }
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .default_headers({
            let mut h = HeaderMap::new();
            h.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
            h
        })
        .build()?;
    let info = probe(&client, url, &build_headers(headers)).await?;
    let filename = info
        .filename
        .or_else(|| filename_from_url(&info.final_url))
        .or_else(|| filename_from_url(url))
        .unwrap_or_else(|| "download".into());
    let title = detect_title(&filename, url);
    let folder = safe_folder_name(&title);
    Ok(UrlProbe { title, filename, folder, content_length_bytes: info.size })
}

fn norm_url(url: &str) -> String {
    reqwest::Url::parse(url.trim()).map(|u| u.to_string()).unwrap_or_else(|_| url.trim().to_string())
}

/// Pick and reserve `<base>/<name>`, `<base>/<name> (2)`, ... A folder is taken when another job
/// already uses it or it is a non-empty directory on disk. Done under a lock, so jobs probing at
/// the same time never end up in the same folder.
fn resolve_game_folder(inner: &Inner, job: &Arc<Job>, base: &Path, title: &str) -> std::io::Result<PathBuf> {
    let _guard = lk(&inner.folder_lock);
    let name = safe_folder_name(title);
    let others: Vec<Arc<Job>> = lk(&inner.jobs).iter().filter(|j| !Arc::ptr_eq(j, job)).cloned().collect();
    let taken = |cand: &Path| -> bool {
        let key = library::norm_path(cand);
        others.iter().any(|j| {
            let st = lk(&j.state);
            st.status != JobStatus::Cancelled && library::norm_path(&st.directory) == key
        }) || fs::read_dir(cand).map(|mut d| d.next().is_some()).unwrap_or(false)
    };
    let mut n = 1u32;
    loop {
        let folder = if n == 1 { name.clone() } else { format!("{name} ({n})") };
        let cand = base.join(&folder);
        if !taken(&cand) {
            fs::create_dir_all(&cand)?;
            {
                let mut st = lk(&job.state);
                st.directory = cand.clone();
                st.folder_resolved = true;
            }
            if n > 1 {
                job.set_notice(format!("A folder named \"{name}\" is already in use - saving to \"{folder}\"."), 12.0);
            }
            return Ok(cand);
        }
        n += 1;
        if n > 9999 {
            return Err(std::io::Error::other("could not find a free game folder name"));
        }
    }
}

/// Result of a successful unpack.
struct Extraction {
    dest: PathBuf,
    fate: ArchiveFate,
}

/// Optional extraction, then Completed + event.
async fn finish(cx: &Ctx, final_path: PathBuf) -> Result<(), JobError> {
    let mut result = final_path.clone();
    let mut extracted = false;
    let mut archive = ArchiveFate::None;
    let mut summary = String::new();
    if cx.job.extract {
        if let Some(kind) = archive_kind(&final_path) {
            match extract_phase(cx, &final_path, kind).await? {
                Some(Extraction { dest, fate }) => {
                    result = dest;
                    extracted = true;
                    archive = fate;
                    let mut parts = vec!["Extracted".to_string()];
                    parts.extend(fate.phrase().map(String::from));
                    summary = join_phrases(&parts);
                }
                None => summary = "Downloaded, but not extracted (no WinRAR or 7-Zip found)".into(),
            }
        }
    }
    lk(&cx.job.state).summary = summary; // set before Completed so the first snapshot already has it
    cx.status(JobStatus::Completed);
    let _ = cx.inner.events.send(Event::Completed {
        id: cx.job.id.clone(),
        url: cx.job.url.clone(),
        path: result.to_string_lossy().into_owned(),
        extracted,
        archive,
    });
    Ok(())
}

async fn extract_phase(cx: &Ctx, archive: &Path, kind: ArchiveKind) -> Result<Option<Extraction>, JobError> {
    let job = &cx.job;
    let ex = if kind == ArchiveKind::External {
        let (chosen, fell_back) = choose_extractor(&cx.inner);
        match chosen {
            Some(x) => {
                let pref = *lk(&cx.inner.extractor_pref);
                let msg = if fell_back {
                    let wanted = if pref == ExtractorPref::WinRar { "WinRAR" } else { "7-Zip" };
                    format!("{wanted} is not installed - extracting with {} instead.", x.kind.label())
                } else {
                    format!("Extracting with {}", x.kind.label())
                };
                job.set_notice(msg, 10.0);
                Some(x)
            }
            None => {
                job.set_notice("Neither WinRAR nor 7-Zip was found - archive kept, not extracted.", 20.0);
                return Ok(None);
            }
        }
    } else {
        None
    };
    let stem = archive.file_stem().map(|s| s.to_os_string()).unwrap_or_default();
    let dest = archive.with_file_name(stem);
    let created = !dest.exists();
    let cleanup = |dest: &Path| {
        if created {
            let _ = fs::remove_dir_all(dest);
        }
    };

    lk(&job.state).archive_ready = true;
    job.extract_milli.store(0, Relaxed);
    job.extract_indeterminate.store(matches!(&ex, Some(x) if x.kind == ExtractorKind::WinRar), Relaxed);
    job.extract_stop.store(false, Relaxed);
    cx.status(JobStatus::Extracting);

    let (j, a, d) = (job.clone(), archive.to_path_buf(), dest.clone());
    let mut worker = tokio::task::spawn_blocking(move || match kind {
        ArchiveKind::Zip => extract_zip(&j, &a, &d),
        ArchiveKind::External => match &ex {
            Some(x) => extract_external(&j, x, &a, &d),
            None => Err(ExtractErr::Msg("no extractor available".into())),
        },
    });
    let mut clean = false;
    let outcome = tokio::select! {
        r = &mut worker => Some(r),
        _ = cx.token.cancelled() => None,
    };
    match outcome {
        Some(joined) => match joined {
            Ok(Ok(c)) => clean = c,
            Ok(Err(ExtractErr::Msg(m))) => {
                cleanup(&dest);
                return Err(JobError::Fatal(format!("Extraction failed: {m}")));
            }
            Ok(Err(ExtractErr::Stopped)) => {
                cleanup(&dest);
                return Err(JobError::Stopped);
            }
            Err(e) => {
                cleanup(&dest);
                return Err(JobError::Fatal(format!("Extraction failed: {e}")));
            }
        },
        None => {
            // paused/cancelled/shutdown mid-extraction: stop the worker, wait for it, clean up
            job.extract_stop.store(true, Relaxed);
            if let Some(child) = lk(&job.extract_child).as_mut() {
                let _ = child.kill();
            }
            let _ = worker.await;
            cleanup(&dest);
            return Err(JobError::Stopped);
        }
    }
    job.extract_milli.store(1000, Relaxed);
    // Only reached when unpacking succeeded. The archive is deleted solely after a CLEAN finish
    // (exit code 0 from WinRAR / 7-Zip, or a fully successful native unzip). A warning (exit
    // code 1) keeps it, and errors never get here at all.
    let fate = if !job.delete_archive {
        ArchiveFate::Kept
    } else if !clean {
        ArchiveFate::KeptWarnings
    } else if fs::remove_file(archive).is_ok() {
        ArchiveFate::Deleted
    } else {
        ArchiveFate::DeleteFailed
    };
    {
        let mut st = lk(&job.state);
        st.archive_ready = false;
        st.final_path = Some(dest.clone());
    }
    Ok(Some(Extraction { dest, fate }))
}

// ---- ranged download ---------------------------------------------------------- //
async fn download_ranged(cx: &Ctx, url: &str, part: &Path) -> Result<(), JobError> {
    let pending: Vec<Arc<ChunkState>> =
        lk(&cx.job.state).chunks.iter().filter(|c| c.pos() <= c.end).cloned().collect();

    // persist chunk positions about once a second while running
    let saver_job = cx.job.clone();
    let saver = tokio::spawn(async move {
        loop {
            tokio::time::sleep(META_SAVE_EVERY).await;
            saver_job.save_meta();
        }
    });
    let result = try_join_all(pending.iter().map(|c| download_chunk(cx, url, part, c.clone()))).await;
    saver.abort();
    result.map(|_| ())
}

async fn download_chunk(cx: &Ctx, url: &str, part: &Path, chunk: Arc<ChunkState>) -> Result<(), JobError> {
    let mut attempt = 0u32;
    let mut waiting = false;
    while chunk.pos() <= chunk.end {
        let before = chunk.pos();
        match fetch_range(cx, url, part, &chunk).await {
            Ok(()) if waiting => {
                waiting = false;
                if cx.job.waiting_connections.fetch_sub(1, Relaxed) == 1 {
                    cx.status(JobStatus::Downloading);
                }
            }
            Ok(()) => {}
            Err(Attempt::Retry(msg)) => {
                if chunk.pos() > before {
                    attempt = 0; // progress made -> reset the failure streak
                }
                attempt = attempt.saturating_add(1);
                let delay = backoff_delay(attempt);
                if attempt > cx.job.retries {
                    if !waiting {
                        waiting = true;
                        cx.job.waiting_connections.fetch_add(1, Relaxed);
                    }
                    cx.status(JobStatus::WaitingNetwork);
                    cx.job.set_notice("Waiting for Network...", delay.as_secs_f64() + 3.0);
                } else {
                    cx.job.set_notice(
                        format!("Connection {}: {msg} - retry {attempt}/{} in {:.0}s", chunk.index + 1, cx.job.retries, delay.as_secs_f64()),
                        delay.as_secs_f64() + 3.0,
                    );
                }
                cx.sleep(delay).await?;
            }
            Err(other) => return Err(other.into()),
        }
    }
    Ok(())
}

async fn fetch_range(cx: &Ctx, url: &str, part: &Path, chunk: &Arc<ChunkState>) -> Result<(), Attempt> {
    let start = chunk.pos();
    let mut headers = cx.hdrs();
    headers.insert(RANGE, HeaderValue::from_str(&format!("bytes={start}-{}", chunk.end)).expect("ascii"));
    let send = cx.client().get(url).headers(headers).send();
    let resp = tokio::select! {
        _ = cx.token.cancelled() => return Err(Attempt::Stop),
        r = send => r.map_err(net_err)?,
    };
    check_status(&resp, true)?;
    if let Some(s) = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).and_then(parse_range_start) {
        if s != start {
            return Err(Attempt::Fatal("server returned an unexpected byte range".into()));
        }
    }

    let mut file = tokio::fs::OpenOptions::new().write(true).open(part).await.map_err(io_fatal)?;
    file.seek(std::io::SeekFrom::Start(start)).await.map_err(io_fatal)?;
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            _ = cx.token.cancelled() => return Err(Attempt::Stop),
            n = stream.next() => n,
        };
        let bytes = match next {
            None => break,
            Some(Err(e)) => return Err(Attempt::Retry(format!("{e}"))),
            Some(Ok(b)) => b,
        };
        let pos = chunk.pos();
        if pos > chunk.end {
            break;
        }
        let remaining = chunk.end - pos + 1;
        let data = if bytes.len() as u64 > remaining { &bytes[..remaining as usize] } else { &bytes[..] };
        for piece in data.chunks(READ_BUFFER as usize) {
            tokio::select! {
                _ = cx.token.cancelled() => return Err(Attempt::Stop),
                _ = cx.inner.limiter.acquire(piece.len() as u64) => {}
            }
            // write BEFORE advancing `pos`: saved positions never run ahead of the disk
            file.write_all(piece).await.map_err(io_fatal)?;
            chunk.pos.fetch_add(piece.len() as u64, Relaxed);
            cx.job.speed.record(piece.len() as u64);
        }
        file.flush().await.map_err(io_fatal)?;
        if chunk.pos() > chunk.end {
            break;
        }
    }
    if chunk.pos() <= chunk.end {
        Err(Attempt::Retry("connection closed early".into()))
    } else {
        Ok(())
    }
}

// ---- single stream (not resumable) ------------------------------------------------ //
async fn download_single(cx: &Ctx, url: &str, part: &Path) -> Result<(), JobError> {
    let mut attempt = 0u32;
    let mut waiting = false;
    loop {
        match single_attempt(cx, url, part).await {
            Ok(()) if waiting => {
                cx.job.waiting_connections.fetch_sub(1, Relaxed);
                cx.status(JobStatus::Downloading);
                return Ok(());
            }
            Ok(()) => return Ok(()),
            Err(Attempt::Retry(msg)) => {
                attempt = attempt.saturating_add(1);
                let delay = backoff_delay(attempt);
                if attempt > cx.job.retries {
                    if !waiting {
                        waiting = true;
                        cx.job.waiting_connections.fetch_add(1, Relaxed);
                    }
                    cx.status(JobStatus::WaitingNetwork);
                    cx.job.set_notice("Waiting for Network...", delay.as_secs_f64() + 3.0);
                } else {
                    cx.job.set_notice(
                        format!("{msg} - restarting, retry {attempt}/{} in {:.0}s", cx.job.retries, delay.as_secs_f64()),
                        delay.as_secs_f64() + 3.0,
                    );
                }
                cx.sleep(delay).await?;
            }
            Err(other) => return Err(other.into()),
        }
    }
}

async fn single_attempt(cx: &Ctx, url: &str, part: &Path) -> Result<(), Attempt> {
    let send = cx.client().get(url).headers(cx.hdrs()).send();
    let resp = tokio::select! {
        _ = cx.token.cancelled() => return Err(Attempt::Stop),
        r = send => r.map_err(net_err)?,
    };
    check_status(&resp, false)?;
    {
        let mut st = lk(&cx.job.state);
        if st.total.is_none() {
            st.total = resp.content_length();
        }
    }
    cx.job.single_bytes.store(0, Relaxed); // can't resume: restart from zero
    cx.job.speed.reset();
    let mut file = tokio::fs::File::create(part).await.map_err(io_fatal)?;
    let mut stream = resp.bytes_stream();
    let mut got = 0u64;
    loop {
        let next = tokio::select! {
            _ = cx.token.cancelled() => return Err(Attempt::Stop),
            n = stream.next() => n,
        };
        let bytes = match next {
            None => break,
            Some(Err(e)) => return Err(Attempt::Retry(format!("{e}"))),
            Some(Ok(b)) => b,
        };
        for piece in bytes.chunks(READ_BUFFER as usize) {
            tokio::select! {
                _ = cx.token.cancelled() => return Err(Attempt::Stop),
                _ = cx.inner.limiter.acquire(piece.len() as u64) => {}
            }
            file.write_all(piece).await.map_err(io_fatal)?;
            got += piece.len() as u64;
            cx.job.single_bytes.store(got, Relaxed);
            cx.job.speed.record(piece.len() as u64);
        }
    }
    file.flush().await.map_err(io_fatal)?;
    let total = lk(&cx.job.state).total;
    if matches!(total, Some(t) if t != got) {
        return Err(Attempt::Retry(format!("got {got} of {} bytes", total.unwrap_or(0))));
    }
    Ok(())
}

// --------------------------------------------------------------------------- //
// DownloadManager
// --------------------------------------------------------------------------- //
/// Cheap-to-clone handle (an `Arc` inside). Put it in Tauri's managed state.
#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<Inner>,
}

impl DownloadManager {
    /// Must be called from inside a Tokio runtime (`#[tokio::main]`, or Tauri's async runtime).
    pub fn new(cfg: ManagerConfig) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .default_headers({
                let mut h = HeaderMap::new();
                // compressed bodies would make Content-Length / byte ranges unreliable
                h.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
                h
            })
            .build()
            .expect("failed to build HTTP client");
        let (events, _) = broadcast::channel(512);
        let inner = Arc::new(Inner {
            default_dir: Mutex::new(cfg.default_dir),
            jobs: Mutex::new(Vec::new()),
            max_concurrent: AtomicUsize::new(cfg.max_concurrent.max(1)),
            limiter: RateLimiter::new(cfg.speed_limit_bps),
            client,
            queue_file: cfg.queue_file,
            save_lock: Mutex::new(()),
            events,
            closed: AtomicBool::new(false),
            runtime: tokio::runtime::Handle::current(),
            autosave: Mutex::new(None),
            extractors: Mutex::new(detect_extractors()),
            extractor_pref: Mutex::new(cfg.extractor),
            folder_lock: Mutex::new(()),
        });
        restore_queue(&inner);
        let i = inner.clone();
        let task = inner.runtime.spawn(async move {
            loop {
                tokio::time::sleep(AUTOSAVE_EVERY).await;
                if lk(&i.jobs).iter().any(|j| lk(&j.state).status.is_running()) {
                    save_queue(&i); // keeps downloaded_bytes fresh
                }
            }
        });
        *lk(&inner.autosave) = Some(task);
        Self { inner }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    /// Queue a download and return its job id immediately.
    pub fn add(&self, url: &str, opts: AddOptions) -> Result<String> {
        if self.inner.closed.load(Relaxed) {
            return Err(anyhow!("DownloadManager has been shut down"));
        }
        match reqwest::Url::parse(url) {
            Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some() => {}
            _ => return Err(anyhow!("not a valid http(s) URL: {url:?}")),
        }
        let default_dir = lk(&self.inner.default_dir).clone();
        let job = Arc::new(Job::new(
            url, opts.output.as_deref(), &default_dir, opts.connections, opts.retries,
            opts.restart, opts.extract, opts.delete_archive, opts.headers,
            opts.title.as_deref(), opts.game_folder,
        ));
        let id = job.id.clone();
        {
            // check + insert under one lock: the same URL can never be queued twice
            let mut jobs = lk(&self.inner.jobs);
            let key = norm_url(url);
            let dup = jobs
                .iter()
                .find(|j| norm_url(&j.url) == key && !lk(&j.state).status.is_final())
                .map(|j| lk(&j.state).status);
            if let Some(status) = dup {
                return Err(anyhow!("That URL is already in your downloads ({}).", status.label()));
            }
            jobs.push(job);
        }
        save_queue(&self.inner);
        pump(&self.inner);
        Ok(id)
    }

    /// Status of a not-yet-finished job (queued, running, paused or failed) for this URL, if any.
    pub fn active_job_status_for_url(&self, url: &str) -> Option<JobStatus> {
        let key = norm_url(url);
        lk(&self.inner.jobs)
            .iter()
            .find(|j| norm_url(&j.url) == key && !lk(&j.state).status.is_final())
            .map(|j| lk(&j.state).status)
    }

    pub fn jobs(&self) -> Vec<JobSnapshot> {
        lk(&self.inner.jobs).iter().map(|j| j.snapshot()).collect()
    }

    pub fn job(&self, id: &str) -> Option<JobSnapshot> {
        find_job(&self.inner, id).map(|j| j.snapshot())
    }

    /// Release connections, keep .part/.meta.json. False if not pausable (stopped,
    /// extracting, or the server has no range support so progress can't be kept).
    pub fn pause(&self, id: &str) -> bool {
        let Some(job) = find_job(&self.inner, id) else { return false };
        let (status, running, resumable) = {
            let st = lk(&job.state);
            (st.status, st.running, st.resumable)
        };
        match status {
            JobStatus::Queued if !running => {
                set_status(&self.inner, &job, JobStatus::Paused);
                true
            }
            JobStatus::Queued | JobStatus::Probing => self.stop(&job, Stop::Pause),
            JobStatus::Downloading | JobStatus::WaitingNetwork if resumable != Some(false) => self.stop(&job, Stop::Pause),
            _ => false,
        }
    }

    fn stop(&self, job: &Arc<Job>, reason: Stop) -> bool {
        *lk(&job.stop_reason) = Some(reason);
        lk(&job.token).cancel();
        true
    }

    /// Continue a Paused job, or retry a Failed one.
    pub fn resume(&self, id: &str) -> bool {
        let Some(job) = find_job(&self.inner, id) else { return false };
        {
            let mut st = lk(&job.state);
            if !matches!(st.status, JobStatus::Paused | JobStatus::PausedDiskFull | JobStatus::Failed) {
                return false;
            }
            st.error = None;
        }
        set_status(&self.inner, &job, JobStatus::Queued);
        pump(&self.inner);
        true
    }

    /// Override `max_concurrent` to immediately start a waiting Queued (or Paused/Failed) job.
    pub fn start_now(&self, id: &str) -> bool {
        if self.inner.closed.load(Relaxed) {
            return false;
        }
        let Some(job) = find_job(&self.inner, id) else { return false };
        {
            let mut st = lk(&job.state);
            if st.running || !matches!(st.status, JobStatus::Queued | JobStatus::Paused | JobStatus::PausedDiskFull | JobStatus::Failed) {
                return false;
            }
            st.error = None;
            st.running = true;
        }
        spawn_job(&self.inner, &job);
        true
    }

    /// Stop and delete the .part / .meta.json files (a finished archive is kept).
    pub fn cancel(&self, id: &str) -> bool {
        let Some(job) = find_job(&self.inner, id) else { return false };
        let (status, running) = {
            let st = lk(&job.state);
            (st.status, st.running)
        };
        if status.is_final() {
            return false;
        }
        if running && (status.is_running() || status == JobStatus::Queued) {
            return self.stop(&job, Stop::Cancel); // run_job cleans up + sets Cancelled
        }
        *lk(&job.stop_reason) = Some(Stop::Cancel);
        job.discard_files();
        job.remove_empty_game_folder();
        set_status(&self.inner, &job, JobStatus::Cancelled);
        true
    }

    /// Forget a job (cancelling it first if it's unfinished).
    pub fn remove(&self, id: &str) {
        let Some(job) = find_job(&self.inner, id) else { return };
        if !lk(&job.state).status.is_final() {
            self.cancel(id);
        }
        lk(&self.inner.jobs).retain(|j| j.id != id);
        save_queue(&self.inner);
    }

    /// Remove every Completed / Cancelled job. Returns how many.
    pub fn clear_finished(&self) -> usize {
        let n = {
            let mut jobs = lk(&self.inner.jobs);
            let before = jobs.len();
            jobs.retain(|j| !lk(&j.state).status.is_final());
            before - jobs.len()
        };
        save_queue(&self.inner);
        n
    }

    pub fn pause_all(&self) {
        for j in self.jobs() {
            self.pause(&j.id);
        }
    }

    pub fn resume_all(&self) {
        for j in self.jobs() {
            if matches!(j.status, JobStatus::Paused | JobStatus::PausedDiskFull) {
                self.resume(&j.id);
            }
        }
    }

    pub fn set_max_concurrent(&self, n: usize) {
        self.inner.max_concurrent.store(n.max(1), Relaxed);
        pump(&self.inner);
    }

    /// Global limit in bytes/second shared by all connections; 0 = unlimited.
    pub fn set_speed_limit(&self, bytes_per_sec: u64) {
        self.inner.limiter.set_rate(bytes_per_sec);
    }

    pub fn speed_limit(&self) -> u64 {
        self.inner.limiter.rate()
    }

    /// Replace the result line of a job (the app adds "imported ..." after auto-import).
    pub fn set_summary(&self, id: &str, text: impl Into<String>) {
        if let Some(job) = find_job(&self.inner, id) {
            lk(&job.state).summary = text.into();
            save_queue(&self.inner);
        }
    }

    /// Installed extractors (detected at startup), the preference, and which one would run now.
    pub fn extractor_info(&self) -> ExtractorInfo {
        extractor_info(&self.inner)
    }

    /// Re-scan the machine, e.g. after the user installs WinRAR while Artemis is open.
    pub fn refresh_extractors(&self) -> ExtractorInfo {
        *lk(&self.inner.extractors) = detect_extractors();
        extractor_info(&self.inner)
    }

    pub fn set_extractor_pref(&self, pref: ExtractorPref) {
        *lk(&self.inner.extractor_pref) = pref;
    }

    pub fn set_default_dir(&self, dir: impl Into<PathBuf>) {
        *lk(&self.inner.default_dir) = dir.into();
    }

    /// Pause running jobs (saving their progress), save the queue, stop background tasks.
    pub async fn shutdown(&self) {
        if self.inner.closed.swap(true, Relaxed) {
            return;
        }
        if let Some(t) = lk(&self.inner.autosave).take() {
            t.abort();
        }
        let mut handles = Vec::new();
        for job in lk(&self.inner.jobs).clone() {
            let mut st = lk(&job.state);
            if st.running {
                *lk(&job.stop_reason) = Some(Stop::Shutdown);
                lk(&job.token).cancel();
                if let Some(h) = st.handle.take() {
                    handles.push(h);
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            for h in handles {
                let _ = h.await;
            }
        })
        .await;
        save_queue(&self.inner);
    }
}

/// Reload saved jobs. Anything that was active / queued comes back PAUSED.
fn restore_queue(inner: &Arc<Inner>) {
    let Some(path) = &inner.queue_file else { return };
    let Ok(text) = fs::read_to_string(path) else { return };
    let Ok(file) = serde_json::from_str::<QueueFile>(&text) else {
        eprintln!("artemis: queue file unreadable; starting with an empty queue");
        return;
    };
    let default_dir = lk(&inner.default_dir).clone();
    let mut jobs = lk(&inner.jobs);
    for rec in file.jobs {
        if rec.status == JobStatus::Cancelled {
            continue;
        }
        let job = Job::new(
            &rec.url, Some(Path::new(&rec.directory)), &default_dir, rec.connections, rec.retries,
            false, rec.extract, rec.delete_archive, rec.headers,
            None, rec.game_folder,
        );
        {
            let mut st = lk(&job.state);
            // the record holds the effective directory (already the game subfolder when resolved)
            st.directory = PathBuf::from(&rec.directory);
            st.title = rec.title;
            st.title_custom = rec.title_custom;
            st.folder_resolved = rec.folder_resolved;
            st.forced_name = rec.forced_name;
            if !rec.filename.is_empty() {
                st.filename = rec.filename;
            }
            st.total = rec.total_bytes;
            st.archive_ready = rec.archive_ready;
            st.summary = rec.summary;
            let final_guess = st.directory.join(&st.filename);
            st.part_path = Some(with_suffix(&final_guess, ".part"));
            st.meta_path = Some(with_suffix(&final_guess, ".meta.json"));
            st.final_path = rec.final_path.map(PathBuf::from);
            st.status = match rec.status {
                JobStatus::Completed | JobStatus::Failed | JobStatus::PausedDiskFull => rec.status,
                _ => JobStatus::Paused,
            };
            if matches!(st.status, JobStatus::Failed | JobStatus::PausedDiskFull) {
                st.error = Some(rec.error.unwrap_or_else(|| "Failed".into()));
            }
        }
        job.single_bytes.store(rec.downloaded_bytes, Relaxed);
        jobs.push(Arc::new(job));
    }
}

// --------------------------------------------------------------------------- //
// Tests: a tiny local HTTP server with Range support
// --------------------------------------------------------------------------- //
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn recognizes_storage_full_errors() {
        assert!(is_storage_full(&std::io::Error::from_raw_os_error(112)));
        assert!(is_storage_full(&std::io::Error::from(std::io::ErrorKind::StorageFull)));
        assert!(!is_storage_full(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
    }

    fn test_data(n: usize) -> Arc<Vec<u8>> {
        Arc::new((0..n).map(|i| ((i * 31 + i / 7) % 251) as u8).collect())
    }

    /// GET / HEAD, `Range: bytes=a-b` -> 206, everything else 200. `ranges=false` -> ignores Range.
    async fn serve(data: Arc<Vec<u8>>, ranges: bool) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let data = data.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let req = String::from_utf8_lossy(&buf).to_string();
                    let method = req.split_whitespace().next().unwrap_or("").to_string();
                    let range = req.lines().find_map(|l| {
                        let l = l.to_ascii_lowercase();
                        l.strip_prefix("range: bytes=").map(str::to_string)
                    });
                    let total = data.len();
                    let (status, body, extra) = match (ranges, range) {
                        (true, Some(r)) => {
                            let mut it = r.trim().split('-');
                            let a: usize = it.next().unwrap().parse().unwrap();
                            let b: usize = it.next().unwrap().parse().unwrap();
                            (206, &data[a..=b.min(total - 1)], format!("Content-Range: bytes {a}-{}/{total}\r\n", b.min(total - 1)))
                        }
                        _ => (200, &data[..], String::new()),
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{}Accept-Ranges: {}\r\nETag: \"t1\"\r\nConnection: close\r\n\r\n",
                        body.len(), extra, if ranges { "bytes" } else { "none" }
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = sock.write_all(body).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        addr
    }

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("artemis-test-{name}-{}", new_id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    async fn wait_for(m: &DownloadManager, id: &str, want: JobStatus, secs: u64) -> JobSnapshot {
        let t0 = Instant::now();
        loop {
            let s = m.job(id).unwrap();
            if s.status == want {
                return s;
            }
            assert!(t0.elapsed().as_secs() < secs, "timed out waiting for {want:?}, last: {s:?}");
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    #[tokio::test]
    async fn multi_connection_download_is_byte_exact() {
        let data = test_data(3_000_001);
        let addr = serve(data.clone(), true).await;
        let dir = tmpdir("multi");
        let m = DownloadManager::new(ManagerConfig { default_dir: dir.clone(), ..Default::default() });
        let id = m.add(&format!("http://{addr}/game.bin"), AddOptions { connections: 7, ..Default::default() }).unwrap();
        let snap = wait_for(&m, &id, JobStatus::Completed, 20).await;
        assert_eq!(snap.supports_resume, Some(true));
        assert_eq!(fs::read(dir.join("game.bin")).unwrap(), *data);
        assert!(!dir.join("game.bin.part").exists() && !dir.join("game.bin.meta.json").exists());
        m.shutdown().await;
    }

    #[tokio::test]
    async fn server_without_ranges_falls_back_to_one_stream() {
        let data = test_data(400_000);
        let addr = serve(data.clone(), false).await;
        let dir = tmpdir("single");
        let m = DownloadManager::new(ManagerConfig { default_dir: dir.clone(), ..Default::default() });
        let id = m.add(&format!("http://{addr}/a.bin"), AddOptions::default()).unwrap();
        let snap = wait_for(&m, &id, JobStatus::Completed, 20).await;
        assert_eq!(snap.supports_resume, Some(false));
        assert_eq!(fs::read(dir.join("a.bin")).unwrap(), *data);
        m.shutdown().await;
    }

    #[tokio::test]
    async fn pause_persists_meta_and_resume_finishes() {
        let data = test_data(1_200_000);
        let addr = serve(data.clone(), true).await;
        let dir = tmpdir("pause");
        let q = dir.join("artemis_queue.json");
        let m = DownloadManager::new(ManagerConfig {
            default_dir: dir.clone(), speed_limit_bps: 400_000, queue_file: Some(q.clone()), ..Default::default()
        });
        let id = m.add(&format!("http://{addr}/p.bin"), AddOptions { connections: 4, ..Default::default() }).unwrap();
        let t0 = Instant::now();
        while m.job(&id).unwrap().downloaded_bytes < 250_000 {
            assert!(t0.elapsed().as_secs() < 15, "no progress");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(m.pause(&id));
        let paused = wait_for(&m, &id, JobStatus::Paused, 10).await;
        assert!(dir.join("p.bin.part").exists() && dir.join("p.bin.meta.json").exists());
        assert!(paused.downloaded_bytes > 0 && paused.downloaded_bytes < 1_200_000);

        // a brand-new manager must restore the job as PAUSED from artemis_queue.json
        m.shutdown().await;
        let m2 = DownloadManager::new(ManagerConfig {
            default_dir: dir.clone(), speed_limit_bps: 0, queue_file: Some(q.clone()), ..Default::default()
        });
        let restored = m2.jobs();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].status, JobStatus::Paused);
        assert!(m2.resume(&restored[0].id));
        wait_for(&m2, &restored[0].id, JobStatus::Completed, 20).await;
        assert_eq!(fs::read(dir.join("p.bin")).unwrap(), *data);
        m2.shutdown().await;
    }

    #[tokio::test]
    async fn rate_limiter_caps_throughput() {
        let rl = RateLimiter::new(500_000);
        let t0 = Instant::now();
        for _ in 0..5 {
            rl.acquire(100_000).await;
        }
        let secs = t0.elapsed().as_secs_f64();
        assert!(secs >= 0.8 && secs < 1.6, "500 KB at 500 KB/s took {secs:.2}s");
        let unlimited = RateLimiter::new(0);
        let t1 = Instant::now();
        unlimited.acquire(50_000_000).await;
        assert!(t1.elapsed().as_millis() < 50);
    }

    #[tokio::test]
    async fn zip_is_extracted_and_archive_deleted() {
        // build a zip in memory
        let mut cur = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cur);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("Game/readme.txt", opts).unwrap();
            zw.write_all(&vec![b'x'; 5000]).unwrap();
            zw.start_file("Game/bin/Game.exe", opts).unwrap();
            zw.write_all(&test_data(300_000)).unwrap();
            zw.finish().unwrap();
        }
        let addr = serve(Arc::new(cur.into_inner()), true).await;
        let dir = tmpdir("zip");
        let m = DownloadManager::new(ManagerConfig { default_dir: dir.clone(), ..Default::default() });
        let mut rx = m.subscribe();
        let id = m.add(&format!("http://{addr}/Cool.Game.zip"), AddOptions { extract: true, delete_archive: true, ..Default::default() }).unwrap();
        let snap = wait_for(&m, &id, JobStatus::Completed, 20).await;
        assert!(dir.join("Cool.Game/Game/bin/Game.exe").is_file());
        assert_eq!(snap.summary, "Extracted and removed archive");
        assert!(!dir.join("Cool.Game.zip").exists(), "archive must be deleted");
        assert_eq!(snap.final_path.as_deref(), Some(dir.join("Cool.Game").to_string_lossy().as_ref()));
        let mut saw_extracting = false;
        let mut completed_path = None;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::Status { status: JobStatus::Extracting, .. } => saw_extracting = true,
                Event::Completed { path, .. } => completed_path = Some(path),
                _ => {}
            }
        }
        assert!(saw_extracting && completed_path.unwrap().ends_with("Cool.Game"));
        m.shutdown().await;
    }

    #[tokio::test]
    async fn zip_archive_is_kept_unless_delete_is_enabled() {
        let mut cur = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cur);
            zw.start_file("Game.exe", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(&test_data(50_000)).unwrap();
            zw.finish().unwrap();
        }
        let addr = serve(Arc::new(cur.into_inner()), true).await;
        let dir = tmpdir("zipkeep");
        let m = DownloadManager::new(ManagerConfig { default_dir: dir.clone(), ..Default::default() });
        let id = m.add(&format!("http://{addr}/Keep.zip"), AddOptions { extract: true, ..Default::default() }).unwrap();
        let snap = wait_for(&m, &id, JobStatus::Completed, 20).await;
        assert!(dir.join("Keep/Game.exe").is_file());
        assert!(dir.join("Keep.zip").is_file(), "archive must survive when delete_archive is off");
        assert_eq!(snap.summary, "Extracted and kept archive");
        m.set_summary(&id, "Extracted, imported \"Keep\", and kept archive");
        assert_eq!(m.job(&id).unwrap().summary, "Extracted, imported \"Keep\", and kept archive");
        m.shutdown().await;
    }

    #[test]
    fn phrases_join_like_prose() {
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(join_phrases(&v(&[])), "");
        assert_eq!(join_phrases(&v(&["A"])), "A");
        assert_eq!(join_phrases(&v(&["A", "B"])), "A and B");
        assert_eq!(join_phrases(&v(&["Extracted", "imported \"X\"", "removed archive"])), "Extracted, imported \"X\", and removed archive");
        assert_eq!(ArchiveFate::Deleted.phrase(), Some("removed archive"));
        assert_eq!(ArchiveFate::None.phrase(), None);
    }

    #[tokio::test]
    async fn custom_headers_are_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let s2 = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let s3 = s2.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if req.contains("referer: https://host.example/") && req.contains("cookie: sid=42") {
                        *s3.lock().unwrap() = "ok".into();
                    }
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc").await;
                });
            }
        });
        let dir = tmpdir("hdr");
        let m = DownloadManager::new(ManagerConfig { default_dir: dir.clone(), ..Default::default() });
        let mut headers = HashMap::new();
        headers.insert("Referer".into(), "https://host.example/".into());
        headers.insert("Cookie".into(), "sid=42".into());
        let id = m.add(&format!("http://{addr}/x.bin"), AddOptions { headers, ..Default::default() }).unwrap();
        wait_for(&m, &id, JobStatus::Completed, 10).await;
        assert_eq!(&*seen.lock().unwrap(), "ok");
        m.shutdown().await;
    }

    #[test]
    fn extractor_selection_prefers_and_falls_back() {
        let w = || Some(PathBuf::from("WinRAR.exe"));
        let z = || Some(PathBuf::from("7z.exe"));
        let kind = |p, w, z| pick_extractor(p, w, z).0.map(|x| x.kind);
        assert_eq!(kind(ExtractorPref::Auto, w(), z()), Some(ExtractorKind::WinRar));
        assert_eq!(kind(ExtractorPref::Auto, None, z()), Some(ExtractorKind::SevenZip));
        assert_eq!(kind(ExtractorPref::SevenZip, w(), z()), Some(ExtractorKind::SevenZip));
        assert!(!pick_extractor(ExtractorPref::SevenZip, w(), z()).1);
        assert_eq!(kind(ExtractorPref::WinRar, None, z()), Some(ExtractorKind::SevenZip));
        assert!(pick_extractor(ExtractorPref::WinRar, None, z()).1, "must report the fallback");
        assert_eq!(kind(ExtractorPref::SevenZip, w(), None), Some(ExtractorKind::WinRar));
        assert!(pick_extractor(ExtractorPref::SevenZip, w(), None).1);
        assert_eq!(kind(ExtractorPref::Auto, None, None), None);
        assert_eq!(ExtractorPref::parse("SevenZip"), ExtractorPref::SevenZip);
        assert_eq!(ExtractorPref::parse("whatever"), ExtractorPref::Auto);
    }

    #[test]
    fn extractor_command_lines() {
        let strs = |v: Vec<OsString>| v.iter().map(|x| x.to_string_lossy().into_owned()).collect::<Vec<String>>();
        let sep = std::path::MAIN_SEPARATOR;
        let (a, d) = (Path::new("a.rar"), Path::new("out"));
        assert_eq!(
            strs(extract_args(ExtractorKind::WinRar, a, d)),
            ["x", "-y", "-o+", "a.rar", format!("out{sep}").as_str()]
        );
        assert_eq!(
            strs(extract_args(ExtractorKind::SevenZip, a, d)),
            ["x", "-y", "-bso0", "-bsp1", "-oout", "a.rar"]
        );
        let once = with_trailing_sep(Path::new("x"));
        assert!(once.ends_with(sep));
        assert_eq!(with_trailing_sep(Path::new(&once)), once, "separator must not be doubled");
    }

    #[test]
    fn filename_parsing() {
        assert_eq!(filename_from_url("https://x.y/a/b/My%20Game.zip?token=1").as_deref(), Some("My Game.zip"));
        let mut h = HeaderMap::new();
        h.insert(CONTENT_DISPOSITION, HeaderValue::from_static("attachment; filename*=UTF-8''Caf%C3%A9.zip"));
        assert_eq!(filename_from_headers(&h).as_deref(), Some("Café.zip"));
        h.insert(CONTENT_DISPOSITION, HeaderValue::from_static("attachment; filename=\"../evil:name.zip\""));
        assert_eq!(filename_from_headers(&h).as_deref(), Some("evil_name.zip"));
    }

    #[tokio::test]
    async fn queue_waits_for_slot_auto_starts_and_supports_start_now() {
        assert_eq!(DEFAULT_MAX_CONCURRENT, 1);
        let data = test_data(500_000);
        let addr = serve(data.clone(), true).await;
        let dir = tmpdir("queue");
        let m = DownloadManager::new(ManagerConfig {
            default_dir: dir.clone(),
            speed_limit_bps: 150_000,
            ..Default::default()
        });

        let id1 = m.add(&format!("http://{addr}/first.bin"), AddOptions { connections: 2, ..Default::default() }).unwrap();
        wait_for(&m, &id1, JobStatus::Downloading, 10).await;

        let id2 = m.add(&format!("http://{addr}/second.bin"), AddOptions { connections: 2, ..Default::default() }).unwrap();
        let id3 = m.add(&format!("http://{addr}/third.bin"), AddOptions { connections: 2, ..Default::default() }).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(m.job(&id2).unwrap().status, JobStatus::Queued);
        assert_eq!(m.job(&id3).unwrap().status, JobStatus::Queued);

        // Start Now overrides max_concurrent = 1 for id3 while id2 waits in queue.
        assert!(m.start_now(&id3));
        assert!(!m.start_now(&id3), "already-running job cannot start_now twice");
        m.set_speed_limit(0);

        wait_for(&m, &id1, JobStatus::Completed, 20).await;
        wait_for(&m, &id3, JobStatus::Completed, 20).await;
        // id2 must auto-start once an active slot frees up and finish too.
        wait_for(&m, &id2, JobStatus::Completed, 20).await;
        assert_eq!(fs::read(dir.join("second.bin")).unwrap(), *data);
        assert_eq!(fs::read(dir.join("third.bin")).unwrap(), *data);
        m.shutdown().await;
    }

    #[test]
    fn folder_names_are_safe() {
        assert_eq!(safe_folder_name("Fate/Grand Order: Arcade"), "Fate Grand Order Arcade");
        assert_eq!(safe_folder_name("  ..Hades.. "), "Hades");
        assert_eq!(safe_folder_name("CON"), "CON_");
        assert_eq!(safe_folder_name("???"), "Download");
        assert!(safe_folder_name(&"x".repeat(300)).chars().count() <= 80);
        assert_eq!(detect_title("Cyberpunk.2077.v2.1.Repack.rar", "https://x/y"), "Cyberpunk 2077");
        assert_eq!(detect_title("", "https://x/Portal.2.zip"), "Portal 2");
        assert_eq!(norm_url("HTTP://Host.Example/a"), norm_url(" http://host.example/a "));
    }

    #[tokio::test]
    async fn probe_game_info_reads_the_name_without_downloading() {
        let addr = serve(test_data(10_000), true).await;
        let p = probe_game_info(&format!("http://{addr}/Cyberpunk.2077.v2.1.Repack-FitGirl.rar?x=1"), &HashMap::new()).await.unwrap();
        assert_eq!(p.title, "Cyberpunk 2077");
        assert_eq!(p.filename, "Cyberpunk.2077.v2.1.Repack-FitGirl.rar");
        assert_eq!(p.folder, "Cyberpunk 2077");
        assert!(probe_game_info("ftp://x/y.zip", &HashMap::new()).await.is_err());
        assert!(probe_game_info("not a url", &HashMap::new()).await.is_err());
    }

    #[tokio::test]
    async fn same_url_is_rejected_while_active() {
        let addr = serve(test_data(500_000), true).await;
        let dir = tmpdir("dup");
        let m = DownloadManager::new(ManagerConfig { default_dir: dir.clone(), speed_limit_bps: 100_000, ..Default::default() });
        let url = format!("http://{addr}/dup.bin");
        let id = m.add(&url, AddOptions::default()).unwrap();
        let err = m.add(&url, AddOptions::default()).unwrap_err().to_string();
        assert!(err.contains("already in your downloads"), "{err}");
        assert_eq!(m.jobs().len(), 1);
        assert!(m.active_job_status_for_url(&url).is_some());
        assert!(m.cancel(&id));
        wait_for(&m, &id, JobStatus::Cancelled, 10).await;
        assert!(m.active_job_status_for_url(&url).is_none());
        m.add(&url, AddOptions::default()).expect("allowed again once the first one is cancelled");
        m.shutdown().await;
    }

    #[tokio::test]
    async fn game_folders_are_named_and_deduplicated() {
        let data = test_data(200_000);
        let addr = serve(data.clone(), true).await;
        let dir = tmpdir("gamefolder"); // base dir that does not exist yet must still be a directory
        let base = dir.join("Artemis Games");
        let m = DownloadManager::new(ManagerConfig { default_dir: base.clone(), max_concurrent: 3, ..Default::default() });
        let opts = |title: Option<&str>| AddOptions { game_folder: true, title: title.map(String::from), ..Default::default() };
        let a = m.add(&format!("http://{addr}/Cyberpunk.2077.v2.1.Repack-FitGirl.rar?mirror=1"), opts(None)).unwrap();
        let b = m.add(&format!("http://{addr}/Cyberpunk.2077.v2.1.Repack-FitGirl.rar?mirror=2"), opts(None)).unwrap();
        let c = m.add(&format!("http://{addr}/other.bin"), opts(Some("Custom: Title"))).unwrap();
        let (sa, sb, sc) = (
            wait_for(&m, &a, JobStatus::Completed, 20).await,
            wait_for(&m, &b, JobStatus::Completed, 20).await,
            wait_for(&m, &c, JobStatus::Completed, 20).await,
        );
        assert_eq!(sa.title, "Cyberpunk 2077");
        assert_eq!(sb.title, "Cyberpunk 2077");
        let mut dirs = vec![sa.directory.clone(), sb.directory.clone()];
        dirs.sort();
        assert_eq!(dirs, vec![
            base.join("Cyberpunk 2077").to_string_lossy().into_owned(),
            base.join("Cyberpunk 2077 (2)").to_string_lossy().into_owned(),
        ]);
        for d in &dirs {
            assert_eq!(fs::read(Path::new(d).join("Cyberpunk.2077.v2.1.Repack-FitGirl.rar")).unwrap(), *data);
        }
        assert_eq!(sc.title, "Custom: Title");
        assert_eq!(fs::read(base.join("Custom Title").join("other.bin")).unwrap(), *data);
        m.shutdown().await;
    }

    #[tokio::test]
    async fn cancelled_job_removes_its_empty_game_folder() {
        let addr = serve(test_data(500_000), true).await;
        let dir = tmpdir("cancelfolder");
        let m = DownloadManager::new(ManagerConfig { default_dir: dir.clone(), speed_limit_bps: 50_000, ..Default::default() });
        let id = m.add(&format!("http://{addr}/Some.Game.v1.0.zip"), AddOptions { game_folder: true, ..Default::default() }).unwrap();
        wait_for(&m, &id, JobStatus::Downloading, 10).await;
        assert!(dir.join("Some Game").is_dir());
        assert!(m.cancel(&id));
        wait_for(&m, &id, JobStatus::Cancelled, 10).await;
        assert!(!dir.join("Some Game").exists(), "empty game folder must be cleaned up");
        m.shutdown().await;
    }

    #[tokio::test]
    async fn rate_limiter_wakes_immediately_when_limit_changes() {
        let rl = Arc::new(RateLimiter::new(10_000));
        let rl2 = rl.clone();
        let t0 = Instant::now();
        let h = tokio::spawn(async move {
            rl2.acquire(100_000).await; // would sleep ~10s at 10 KB/s
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        rl.set_rate(0);
        h.await.unwrap();
        assert!(t0.elapsed() < Duration::from_secs(1), "set_rate(0) must wake sleeping workers");
    }
}
