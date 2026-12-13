use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tauri::Emitter;
use tauri::Manager;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const ALLOWED_AUDIO_FORMATS: &[&str] = &["m4a", "mp3", "opus", "flac"];

mod args;
mod text;
mod urls;

use args::{cookie_args, download_args, CHROMIUM_BROWSERS};

use text::{decode_output, parse_progress_percent, sanitize_windows_filename};
use urls::{is_valid_youtube_url, version_is_newer};

use crate::config::load_config;
use crate::hebrew::{contains_hebrew, reverse_hebrew};

const MAX_CONCURRENT: usize = 5;

// --- yt-dlp path resolution ---

fn ytdlp_path(app: &tauri::AppHandle) -> PathBuf {
    // 1. Prefer user-updated binary in app data dir
    let app_data = app.path().app_data_dir().expect("no app data dir");
    let local = if cfg!(windows) {
        app_data.join("yt-dlp.exe")
    } else {
        app_data.join("yt-dlp")
    };
    if local.exists() {
        return local;
    }

    // 2. Bundled sidecar with target triple (dev mode)
    let exe = std::env::current_exe().expect("no exe path");
    let dir = exe.parent().expect("no parent dir");
    if cfg!(windows) {
        let with_triple = dir.join("yt-dlp-x86_64-pc-windows-msvc.exe");
        if with_triple.exists() {
            return with_triple;
        }
        // 3. Sidecar without triple (installed mode)
        let without_triple = dir.join("yt-dlp.exe");
        if without_triple.exists() {
            return without_triple;
        }
    } else {
        let p = dir.join("yt-dlp");
        if p.exists() {
            return p;
        }
    }

    // 4. System PATH fallback
    let cmd = if cfg!(windows) { "where" } else { "which" };
    let mut path_cmd = std::process::Command::new(cmd);
    path_cmd.arg("yt-dlp");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        path_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Ok(output) = path_cmd.output() {
        if output.status.success() {
            let s = String::from_utf8_lossy(&output.stdout);
            if let Some(line) = s.trim().lines().next() {
                let p = PathBuf::from(line);
                if p.exists() {
                    return p;
                }
            }
        }
    }

    // Return expected path (will fail exists() check)
    if cfg!(windows) {
        dir.join("yt-dlp-x86_64-pc-windows-msvc.exe")
    } else {
        dir.join("yt-dlp")
    }
}

/// The `--js-runtimes` value yt-dlp should use, or None when no runtime exists.
///
/// yt-dlp needs a runtime to solve YouTube's signature challenge — the cookie
/// path forces the web/tv client, which fails with "The page needs to be
/// reloaded" otherwise. We bundle deno as a sidecar (yt-dlp's default runtime),
/// so prefer it via an explicit `deno:<path>` since a sidecar is not on PATH.
/// Fall back to a PATH-installed deno/node/bun (handy in dev, or if the sidecar
/// is missing), and to None so the caller omits the flag entirely.
fn js_runtime() -> Option<String> {
    if let Some(deno) = bundled_deno() {
        return Some(format!("deno:{}", deno.to_string_lossy()));
    }
    let finder = if cfg!(windows) { "where" } else { "which" };
    for rt in ["deno", "node", "bun"] {
        let mut cmd = std::process::Command::new(finder);
        cmd.arg(rt);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(output) = cmd.output() {
            if output.status.success() && !output.stdout.is_empty() {
                return Some(rt.to_string());
            }
        }
    }
    None
}

/// Path to the deno sidecar shipped next to the app binary, if present.
/// Mirrors the yt-dlp/ffmpeg lookup: target-triple name in dev, plain in prod.
fn bundled_deno() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let candidates = if cfg!(windows) {
        vec![
            dir.join("deno-x86_64-pc-windows-msvc.exe"),
            dir.join("deno.exe"),
        ]
    } else {
        vec![dir.join("deno")]
    };
    candidates.into_iter().find(|p| p.exists())
}

fn ffmpeg_location() -> String {
    let exe = std::env::current_exe().expect("no exe path");
    let exe_dir = exe.parent().expect("no parent dir");
    exe_dir.to_string_lossy().to_string()
}

/// Write title metadata into audio file via ffmpeg codec copy.
/// If flip_hebrew is true, reverses Hebrew character runs in the title.
async fn embed_title_tag(
    file_path: &std::path::Path,
    title: &str,
    ffmpeg_dir: &str,
    flip_hebrew: bool,
) -> Result<(), String> {
    let final_title = if flip_hebrew && contains_hebrew(title) {
        reverse_hebrew(title)
    } else {
        title.to_string()
    };

    let ffmpeg_bin = if cfg!(windows) {
        let with_triple =
            std::path::Path::new(ffmpeg_dir).join("ffmpeg-x86_64-pc-windows-msvc.exe");
        if with_triple.exists() {
            with_triple
        } else {
            std::path::Path::new(ffmpeg_dir).join("ffmpeg.exe")
        }
    } else {
        std::path::Path::new(ffmpeg_dir).join("ffmpeg")
    };

    let ext = file_path.extension().unwrap_or_default().to_string_lossy();
    let temp_path = file_path.with_extension(format!("tmp_meta.{}", ext));
    let input_path = file_path.to_string_lossy().to_string();
    let metadata_arg = format!("title={}", final_title);
    let temp_str = temp_path.to_string_lossy().to_string();

    // Try with -map 0 first to preserve all streams (including embedded thumbnails)
    let mut ffmpeg_cmd = tokio::process::Command::new(&ffmpeg_bin);
    ffmpeg_cmd
        .args([
            "-nostdin",
            "-i",
            &input_path,
            "-map",
            "0",
            "-metadata",
            &metadata_arg,
            "-codec",
            "copy",
            "-y",
            &temp_str,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        ffmpeg_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = ffmpeg_cmd
        .output()
        .await
        .map_err(|e| format!("ffmpeg failed to start: {}", e))?;

    if !output.status.success() {
        // -map 0 failed (format may not support video/thumbnail stream),
        // retry with audio-only mapping so title still gets embedded
        let _ = std::fs::remove_file(&temp_path);
        let mut ffmpeg_cmd2 = tokio::process::Command::new(&ffmpeg_bin);
        ffmpeg_cmd2
            .args([
                "-nostdin",
                "-i",
                &input_path,
                "-map",
                "0:a",
                "-metadata",
                &metadata_arg,
                "-codec",
                "copy",
                "-y",
                &temp_str,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            ffmpeg_cmd2.creation_flags(CREATE_NO_WINDOW);
        }
        let output2 = ffmpeg_cmd2
            .output()
            .await
            .map_err(|e| format!("ffmpeg failed to start: {}", e))?;

        if !output2.status.success() {
            let _ = std::fs::remove_file(&temp_path);
            let stderr = String::from_utf8_lossy(&output2.stderr);
            return Err(format!("ffmpeg metadata write failed: {}", stderr));
        }
    }

    std::fs::rename(&temp_path, file_path)
        .map_err(|e| format!("failed to rename temp file: {}", e))?;

    Ok(())
}

#[tauri::command]
pub async fn check_binaries(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    let mut missing = Vec::new();

    let ytdlp = ytdlp_path(&app);
    if !ytdlp.exists() {
        missing.push("yt-dlp".to_string());
    }

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("no parent dir")?;
    let ffmpeg_exists = if cfg!(windows) {
        dir.join("ffmpeg-x86_64-pc-windows-msvc.exe").exists() || dir.join("ffmpeg.exe").exists()
    } else {
        dir.join("ffmpeg").exists()
    };
    if !ffmpeg_exists {
        missing.push("ffmpeg".to_string());
    }

    Ok(missing)
}

/// Run yt-dlp with args and return (stdout, stderr, success)
async fn run_ytdlp(
    app: &tauri::AppHandle,
    args: &[&str],
) -> Result<(Vec<u8>, Vec<u8>, bool), String> {
    let mut cmd = tokio::process::Command::new(ytdlp_path(app));
    cmd.args(args)
        .env("PYTHONUTF8", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output().await.map_err(|e| e.to_string())?;

    Ok((output.stdout, output.stderr, output.status.success()))
}

/// Decode process output bytes, handling Windows ANSI code pages (Hebrew, etc.)

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub id: String,
    pub title: String,
    pub url: String,
    pub duration: String,
    pub channel: String,
    pub thumbnail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadProgress {
    pub id: String,
    pub url: String,
    pub percent: f64,
    pub title: Option<String>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlaylistEntry {
    pub id: String,
    pub title: String,
    pub url: String,
    pub duration: String,
    pub thumbnail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlaylistInfo {
    pub title: String,
    pub entries: Vec<PlaylistEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct YtdlpUpdateInfo {
    pub current: String,
    pub latest: String,
    pub update_available: bool,
}

type ChildMap = Arc<Mutex<HashMap<String, u32>>>;
type CancelledSet = Arc<Mutex<std::collections::HashSet<String>>>;

pub struct DownloadState {
    pub children: ChildMap,
    pub cancelled: CancelledSet,
    pub semaphore: Arc<Semaphore>,
}

impl DownloadState {
    pub fn new() -> Self {
        Self {
            children: Arc::new(Mutex::new(HashMap::new())),
            cancelled: Arc::new(Mutex::new(std::collections::HashSet::new())),
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT)),
        }
    }
}

pub struct SearchState {
    pub pid: Arc<Mutex<Option<u32>>>,
}

impl SearchState {
    pub fn new() -> Self {
        Self {
            pid: Arc::new(Mutex::new(None)),
        }
    }
}

fn kill_process_tree(pid: u32) -> Result<(), String> {
    if pid == 0 {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let output = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // taskkill exits non-zero when process already exited — not a real error
            if !stderr.contains("not found") {
                return Err(format!("taskkill failed: {}", stderr));
            }
        }
    }
    #[cfg(unix)]
    {
        let ret = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        if ret != 0 {
            return Err(format!("kill failed: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

// --- Disk space ---

#[tauri::command]
pub async fn check_disk_space(path: String) -> Result<u64, String> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        extern "system" {
            fn GetDiskFreeSpaceExW(
                directory: *const u16,
                free_bytes_available: *mut u64,
                total_bytes: *mut u64,
                total_free_bytes: *mut u64,
            ) -> i32;
        }

        let wide: Vec<u16> = OsStr::new(&path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut free: u64 = 0;
        let mut _total: u64 = 0;
        let mut _total_free: u64 = 0;

        let result =
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut _total, &mut _total_free) };

        if result == 0 {
            return Err("Failed to check disk space".to_string());
        }

        Ok(free)
    }

    #[cfg(unix)]
    {
        use std::ffi::CString;

        let c_path = CString::new(path).map_err(|e| e.to_string())?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };

        if result != 0 {
            return Err("Failed to check disk space".to_string());
        }

        Ok(stat.f_bavail * stat.f_frsize)
    }
}

// --- Commands ---

#[tauri::command]
pub async fn get_ytdlp_version(app: tauri::AppHandle) -> Result<String, String> {
    let (stdout, _, success) = run_ytdlp(&app, &["--version"]).await?;

    if !success {
        return Err("Failed to get yt-dlp version".to_string());
    }

    Ok(decode_output(&stdout).trim().to_string())
}

#[tauri::command]
pub async fn check_ytdlp_update(app: tauri::AppHandle) -> Result<YtdlpUpdateInfo, String> {
    let current = get_ytdlp_version(app).await?;

    let client = reqwest::Client::new();
    let resp: serde_json::Value = client
        .get("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest")
        .header("User-Agent", "yd-app")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    let latest: String = resp["tag_name"].as_str().unwrap_or("").to_string();

    let update_available = !latest.is_empty() && version_is_newer(&latest, &current);

    Ok(YtdlpUpdateInfo {
        current,
        latest,
        update_available,
    })
}

#[tauri::command]
pub async fn update_ytdlp(app: tauri::AppHandle) -> Result<String, String> {
    let app_data = app.path().app_data_dir().expect("no app data dir");
    std::fs::create_dir_all(&app_data).ok();

    let (download_url, binary_name) = if cfg!(windows) {
        (
            "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
            "yt-dlp.exe",
        )
    } else if cfg!(target_os = "macos") {
        (
            "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos",
            "yt-dlp_macos",
        )
    } else {
        (
            "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp",
            "yt-dlp",
        )
    };

    let path: PathBuf = if cfg!(windows) {
        app_data.join("yt-dlp.exe")
    } else {
        app_data.join("yt-dlp")
    };

    let client = reqwest::Client::new();

    // Fetch the checksum file and its detached OpenPGP signature.
    //
    // The checksums and the binary come from the same origin, so on their own
    // they only prove the download was not corrupted. Verifying the signature
    // against yt-dlp's pinned signing key is what proves who produced them.
    let checksums = client
        .get("https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS")
        .header("User-Agent", "yd-app")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .bytes()
        .await
        .map_err(|e| e.to_string())?;

    let signature = client
        .get("https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS.sig")
        .header("User-Agent", "yd-app")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .bytes()
        .await
        .map_err(|e| e.to_string())?;

    crate::signature::verify_ytdlp_checksums(&checksums, &signature)
        .map_err(|e| format!("Refusing to update: {}", e))?;

    let checksums_text = String::from_utf8_lossy(&checksums);

    // Match the filename field exactly. `ends_with` would also accept a future
    // asset whose name merely ends with this one.
    let expected_hash = checksums_text
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let hash = fields.next()?;
            let name = fields.next()?;
            (name.trim_start_matches('*') == binary_name).then(|| hash.to_string())
        })
        .ok_or_else(|| format!("Checksum not found for {}", binary_name))?;

    // Download binary
    let bytes = client
        .get(download_url)
        .header("User-Agent", "yd-app")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .bytes()
        .await
        .map_err(|e| e.to_string())?;

    // Verify checksum before writing
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(&bytes));
    if hash != expected_hash {
        return Err(format!(
            "Checksum mismatch: expected {} got {}",
            expected_hash, hash
        ));
    }

    // Write to temp file, then rename (clean up temp on any error)
    let temp_path = path.with_extension("tmp");
    std::fs::write(&temp_path, &bytes).map_err(|e| e.to_string())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o755))
        {
            let _ = std::fs::remove_file(&temp_path);
            return Err(e.to_string());
        }
    }

    if let Err(e) = std::fs::rename(&temp_path, &path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(e.to_string());
    }

    // Verify new binary works
    get_ytdlp_version(app).await
}

/// Outcome of checking whether the configured cookie source actually works.
#[derive(Debug, Clone, Serialize)]
pub struct CookieTest {
    /// One of: ok, none, decrypt_failed, not_found, blocked, error.
    pub status: String,
    /// Short, redacted yt-dlp output — empty when there is nothing to add.
    pub detail: String,
}

fn classify_cookie_failure(stderr: &str) -> &'static str {
    let lower = stderr.to_lowercase();
    // Chrome 127+ app-bound encryption: cookies are found but undecryptable.
    if lower.contains("dpapi") || lower.contains("failed to decrypt") {
        "decrypt_failed"
    } else if lower.contains("could not find") || lower.contains("does not support") {
        "not_found"
    } else if lower.contains("not a bot") || lower.contains("sign in to confirm") {
        "blocked"
    } else {
        "error"
    }
}

/// Try the configured cookie source against a real (tiny) yt-dlp request.
///
/// Without this, a bad cookie source only shows up as a failed download later.
/// The common case on Windows is cookies that are found but cannot be
/// decrypted, which no amount of retrying will fix.
#[tauri::command]
pub async fn test_cookies(app: tauri::AppHandle) -> Result<CookieTest, String> {
    let config = load_config(&app);
    let cookies = cookie_args(&config);

    if cookies.is_empty() {
        return Ok(CookieTest {
            status: "none".to_string(),
            detail: String::new(),
        });
    }

    // A one-result search is the cheapest request that still loads the cookie
    // jar and talks to YouTube.
    let mut args: Vec<String> = cookies;
    args.extend(
        [
            "--flat-playlist",
            "--no-download",
            "--print",
            "%(id)s",
            "ytsearch1:test",
        ]
        .map(String::from),
    );
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

    let (_, stderr, success) = run_ytdlp(&app, &arg_refs).await?;
    let stderr = decode_output(&stderr);

    // yt-dlp reports an unreadable cookie store as a warning and carries on
    // without cookies, so a zero exit code is not proof the cookies worked.
    let decrypt_failed = classify_cookie_failure(&stderr) == "decrypt_failed"
        && (stderr.to_lowercase().contains("dpapi")
            || stderr.to_lowercase().contains("failed to decrypt"));

    if success && !decrypt_failed {
        return Ok(CookieTest {
            status: "ok".to_string(),
            detail: String::new(),
        });
    }

    let status = if decrypt_failed {
        "decrypt_failed"
    } else {
        classify_cookie_failure(&stderr)
    };

    crate::logging::log_error(&app, "cookie-test", &stderr);

    Ok(CookieTest {
        status: status.to_string(),
        // Redacted, and short enough to sit in the settings panel.
        detail: crate::logging::redact(stderr.lines().last().unwrap_or("").trim())
            .chars()
            .take(300)
            .collect(),
    })
}

/// Whether the selected browser is one that Windows app-bound encryption
/// breaks, so the UI can warn before the user hits it.
#[tauri::command]
pub fn cookie_browser_is_chromium(browser: String) -> bool {
    CHROMIUM_BROWSERS.contains(&browser.trim())
}

#[tauri::command]
pub async fn cancel_search(app: tauri::AppHandle) -> Result<(), String> {
    let state = app.state::<SearchState>();
    let mut pid_lock = state.pid.lock().await;
    if let Some(pid) = pid_lock.take() {
        kill_process_tree(pid).ok();
    }
    Ok(())
}

#[tauri::command]
pub async fn search_youtube(
    app: tauri::AppHandle,
    query: String,
) -> Result<Vec<SearchResult>, String> {
    // Cancel any in-progress search
    {
        let state = app.state::<SearchState>();
        let mut pid_lock = state.pid.lock().await;
        if let Some(old_pid) = pid_lock.take() {
            kill_process_tree(old_pid).ok();
        }
    }

    let query = query.trim().to_string();
    if query.is_empty() || query.len() > 200 {
        return Err("Invalid search query".to_string());
    }
    let query = query.trim_start_matches('-');
    let search_query = format!("ytsearch10:{}", query);

    let cookies = cookie_args(&load_config(&app));

    let mut search_cmd = tokio::process::Command::new(ytdlp_path(&app));
    search_cmd.args(&cookies);
    // Search is interactive — pace requests, but never sleep before them.
    search_cmd.args(["--sleep-requests", "1", "--retries", "3"]);
    // The PREF header only makes sense without real cookies — yt-dlp would
    // otherwise drop it in favour of the cookie jar and warn about the clash.
    if cookies.is_empty() {
        search_cmd.args(["--add-header", "Cookie:PREF=f2=8000000"]);
    }
    search_cmd
        .args([
            "--flat-playlist",
            "--no-download",
            "--print",
            "%(id)s\t%(title)s\t%(url)s\t%(duration_string)s\t%(channel)s\t%(thumbnails.0.url)s",
            &search_query,
        ])
        .env("PYTHONUTF8", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        search_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let child = search_cmd.spawn().map_err(|e| e.to_string())?;

    // Track PID for cancellation
    let pid = child.id().unwrap_or(0);
    {
        let state = app.state::<SearchState>();
        *state.pid.lock().await = Some(pid);
    }

    let output = child.wait_with_output().await.map_err(|e| e.to_string())?;

    // Clear tracked PID
    {
        let state = app.state::<SearchState>();
        let mut pid_lock = state.pid.lock().await;
        if *pid_lock == Some(pid) {
            *pid_lock = None;
        }
    }

    let (stdout_bytes, stderr_bytes, success) =
        (output.stdout, output.stderr, output.status.success());

    if !success {
        let err = decode_output(&stderr_bytes);
        crate::logging::log_error(&app, "search", &err);
        return Err(err);
    }

    let stdout = decode_output(&stdout_bytes);
    let mut results = Vec::new();

    for line in stdout.lines() {
        let parts: Vec<&str> = line.splitn(6, '\t').collect();
        if parts.len() >= 2 {
            let video_id = parts[0];
            let title = parts[1].to_string();
            let url = if parts.len() > 2 && !parts[2].is_empty() && parts[2] != "NA" {
                parts[2].to_string()
            } else {
                format!("https://www.youtube.com/watch?v={}", video_id)
            };
            let duration = if parts.len() > 3 && parts[3] != "NA" {
                parts[3].to_string()
            } else {
                String::new()
            };
            let channel = if parts.len() > 4 && parts[4] != "NA" {
                parts[4].to_string()
            } else {
                String::new()
            };
            let thumbnail = if parts.len() > 5 && parts[5] != "NA" {
                parts[5].to_string()
            } else {
                format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", video_id)
            };

            results.push(SearchResult {
                id: video_id.to_string(),
                title,
                url,
                duration,
                channel,
                thumbnail,
            });
        }
    }

    Ok(results)
}

#[tauri::command]
pub async fn fetch_playlist(app: tauri::AppHandle, url: String) -> Result<PlaylistInfo, String> {
    if !is_valid_youtube_url(&url) {
        return Err("Invalid URL: only YouTube URLs are allowed".to_string());
    }

    // Cookies (when configured) go first so they also cover the metadata fetch —
    // playlist listing hits the same bot check as downloading does.
    let mut args: Vec<String> = cookie_args(&load_config(&app));
    args.extend(
        [
            "--flat-playlist",
            "--no-download",
            "--print",
            "playlist:YTDL_PLAYLIST_TITLE:%(playlist_title)s",
            "--print",
            "%(id)s\t%(title)s\t%(url)s\t%(duration_string)s\t%(thumbnails.0.url)s",
            url.as_str(),
        ]
        .map(String::from),
    );
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

    let (stdout, stderr, success) = run_ytdlp(&app, &arg_refs).await?;

    if !success {
        let err = decode_output(&stderr);
        crate::logging::log_error(&app, "playlist", &err);
        return Err(err);
    }

    let stdout = decode_output(&stdout);
    let mut playlist_title = String::new();
    let mut entries = Vec::new();

    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(title) = line.strip_prefix("YTDL_PLAYLIST_TITLE:") {
            if playlist_title.is_empty() && title != "NA" {
                playlist_title = title.to_string();
            }
            continue;
        }

        let parts: Vec<&str> = line.splitn(5, '\t').collect();
        if parts.len() >= 2 {
            let video_id = parts[0];
            let title = parts[1].to_string();
            let url = format!("https://www.youtube.com/watch?v={}", video_id);
            let duration = if parts.len() > 3 && parts[3] != "NA" {
                parts[3].to_string()
            } else {
                String::new()
            };
            let thumbnail = if parts.len() > 4 && parts[4] != "NA" {
                parts[4].to_string()
            } else {
                format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", video_id)
            };

            entries.push(PlaylistEntry {
                id: video_id.to_string(),
                title,
                url,
                duration,
                thumbnail,
            });
        }
    }

    if entries.is_empty() {
        return Err("No entries found in playlist".to_string());
    }

    Ok(PlaylistInfo {
        title: playlist_title,
        entries,
    })
}

#[tauri::command]
pub async fn download(app: tauri::AppHandle, url: String) -> Result<String, String> {
    if !is_valid_youtube_url(&url) {
        return Err("Invalid URL: only YouTube URLs are allowed".to_string());
    }

    let id = Uuid::new_v4().to_string();
    let config = load_config(&app);

    if !ALLOWED_AUDIO_FORMATS.contains(&config.audio_format.as_str()) {
        return Err(format!("Invalid audio format: {}", config.audio_format));
    }
    let state = app.state::<DownloadState>();
    let semaphore = state.semaphore.clone();
    let children = state.children.clone();
    let cancelled = state.cancelled.clone();
    let ffmpeg_path = ffmpeg_location();
    let bin_path = ytdlp_path(&app);

    let id_clone = id.clone();
    let url_clone = url.clone();

    // Emit initial state
    app.emit(
        "download-progress",
        DownloadProgress {
            id: id.clone(),
            url: url.clone(),
            percent: 0.0,
            title: None,
            status: "queued".to_string(),
            error: None,
        },
    )
    .ok();

    tauri::async_runtime::spawn(async move {
        let _permit = semaphore.acquire().await.expect("semaphore closed");

        app.emit(
            "download-progress",
            DownloadProgress {
                id: id_clone.clone(),
                url: url_clone.clone(),
                percent: 0.0,
                title: None,
                status: "downloading".to_string(),
                error: None,
            },
        )
        .ok();

        let output_template = format!("{}/%(title)s.%(ext)s", config.download_dir);
        let mut cmd = tokio::process::Command::new(&bin_path);
        cmd.env("PYTHONUTF8", "1");
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let result = cmd
            .args(download_args(
                &config,
                &ffmpeg_path,
                &output_template,
                &url_clone,
                js_runtime().as_deref(),
            ))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();

        match result {
            Ok(mut child) => {
                let pid = child.id().unwrap_or(0);
                if pid != 0 {
                    let mut map = children.lock().await;
                    map.insert(id_clone.clone(), pid);
                }

                let stdout = child.stdout.take().unwrap();
                let stderr = child.stderr.take().unwrap();

                // Merge stdout + stderr via channel (read raw bytes to handle non-UTF-8)
                let (tx, mut rx) = tokio::sync::mpsc::channel::<(bool, String)>(100);

                let tx_out = tx.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stdout);
                    let mut buf = Vec::new();
                    while reader.read_until(b'\n', &mut buf).await.unwrap_or(0) > 0 {
                        let line = decode_output(&buf);
                        let _ = tx_out.send((false, line)).await;
                        buf.clear();
                    }
                });

                let tx_err = tx;
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stderr);
                    let mut buf = Vec::new();
                    while reader.read_until(b'\n', &mut buf).await.unwrap_or(0) > 0 {
                        let line = decode_output(&buf);
                        let _ = tx_err.send((true, line)).await;
                        buf.clear();
                    }
                });

                let mut title: Option<String> = None;
                let mut filepath: Option<String> = None;
                let mut last_stderr = String::new();
                // yt-dlp can print warnings after the fatal error, so keep the
                // first real ERROR line — that's what the UI maps to a friendly
                // message (e.g. YouTube's "not a bot" check).
                let mut first_error: Option<String> = None;
                let mut already_exists = false;

                while let Some((is_stderr, line)) = rx.recv().await {
                    let line = line.trim().to_string();

                    if is_stderr && !line.is_empty() {
                        last_stderr = line.clone();
                        if first_error.is_none() && line.starts_with("ERROR:") {
                            first_error = Some(line.clone());
                        }
                    }

                    if line.contains("has already been downloaded") {
                        already_exists = true;
                    }

                    if title.is_none() {
                        if let Some(t) = line.strip_prefix("YTDL_TITLE:") {
                            title = Some(t.to_string());
                        }
                    }

                    if filepath.is_none() {
                        if let Some(p) = line.strip_prefix("YTDL_FILEPATH:") {
                            filepath = Some(p.to_string());
                        }
                    }

                    if let Some(pct) = parse_progress_percent(&line) {
                        {
                            let status = if line.contains("[ExtractAudio]")
                                || line.contains("[VideoConvertor]")
                                || line.contains("Post-process")
                            {
                                "converting"
                            } else {
                                "downloading"
                            };
                            app.emit(
                                "download-progress",
                                DownloadProgress {
                                    id: id_clone.clone(),
                                    url: url_clone.clone(),
                                    percent: pct,
                                    title: title.clone(),
                                    status: status.to_string(),
                                    error: None,
                                },
                            )
                            .ok();
                        }
                    }

                    if line.contains("[ExtractAudio]") || line.contains("[VideoConvertor]") {
                        app.emit(
                            "download-progress",
                            DownloadProgress {
                                id: id_clone.clone(),
                                url: url_clone.clone(),
                                percent: 100.0,
                                title: title.clone(),
                                status: "converting".to_string(),
                                error: None,
                            },
                        )
                        .ok();
                    }
                }

                let exit = child.wait().await;
                let was_cancelled = cancelled.lock().await.remove(&id_clone);
                let success = exit.as_ref().map(|s| s.success()).unwrap_or(false);
                let exit_code = exit.ok().and_then(|s: std::process::ExitStatus| s.code());

                // Post-process: embed title tag via ffmpeg
                if success && !already_exists && config.embed_title {
                    if let Some(ref t) = title {
                        // Try yt-dlp's reported filepath first; if it doesn't exist,
                        // reconstruct using the same fullwidth-char sanitization yt-dlp
                        // applies with --windows-filenames
                        let mut file_path = filepath.as_ref().map(PathBuf::from);
                        if file_path.as_ref().map(|p| !p.exists()).unwrap_or(true) {
                            let sanitized = sanitize_windows_filename(t);
                            file_path = Some(
                                PathBuf::from(&config.download_dir)
                                    .join(format!("{}.{}", sanitized, config.audio_format)),
                            );
                        }
                        // Fallback: prefix search for encoding edge cases (e.g. é lost in pipe)
                        if file_path.as_ref().map(|p| !p.exists()).unwrap_or(true) {
                            let sanitized = sanitize_windows_filename(t);
                            let prefix: String = sanitized.chars().take(20).collect();
                            let ext_suffix = format!(".{}", config.audio_format);
                            if let Ok(entries) = std::fs::read_dir(&config.download_dir) {
                                for entry in entries.filter_map(|e| e.ok()) {
                                    let name = entry.file_name().to_string_lossy().to_string();
                                    if name.starts_with(&prefix) && name.ends_with(&ext_suffix) {
                                        file_path = Some(entry.path());
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(ref fp) = file_path {
                            if fp.exists() {
                                if let Err(e) = embed_title_tag(
                                    fp,
                                    t,
                                    &ffmpeg_path,
                                    config.flip_hebrew_in_title,
                                )
                                .await
                                {
                                    eprintln!("embed_title_tag failed: {}", e);
                                }
                            }
                        }
                    }
                }

                if let Some(ref err) = first_error {
                    crate::logging::log_error(&app, "download", err);
                }

                // Record what actually landed on disk, so the list survives a
                // restart and a failed batch can be resumed from history.
                if success && !was_cancelled {
                    crate::history::record(
                        &app,
                        &url_clone,
                        title.as_deref().unwrap_or(&url_clone),
                        filepath.clone(),
                        &config.audio_format,
                    );
                }

                let (status, error): (String, Option<String>) = if was_cancelled {
                    ("cancelled".to_string(), None)
                } else if success && already_exists {
                    ("already_exists".to_string(), None)
                } else if success {
                    ("done".to_string(), None)
                } else {
                    (
                        "error".to_string(),
                        Some(match (&first_error, last_stderr.is_empty()) {
                            (Some(err), _) => err.clone(),
                            (None, false) => last_stderr.clone(),
                            (None, true) => {
                                format!("yt-dlp exited with code {:?}", exit_code)
                            }
                        }),
                    )
                };

                app.emit(
                    "download-progress",
                    DownloadProgress {
                        id: id_clone.clone(),
                        url: url_clone.clone(),
                        percent: if success { 100.0 } else { 0.0 },
                        title: title.clone(),
                        status,
                        error,
                    },
                )
                .ok();

                {
                    let mut map = children.lock().await;
                    map.remove(&id_clone);
                }
            }
            Err(e) => {
                let err_str = e.to_string();
                crate::logging::log_error(&app, "download-spawn", &err_str);
                // Clean up PID map in case it was inserted
                children.lock().await.remove(&id_clone);
                app.emit(
                    "download-progress",
                    DownloadProgress {
                        id: id_clone.clone(),
                        url: url_clone.clone(),
                        percent: 0.0,
                        title: None,
                        status: "error".to_string(),
                        error: Some(err_str),
                    },
                )
                .ok();
            }
        }
    });

    Ok(id)
}

#[tauri::command]
pub async fn download_batch(
    app: tauri::AppHandle,
    urls: Vec<String>,
) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    for url in urls {
        let url = url.trim().to_string();
        if url.is_empty() {
            continue;
        }
        let id = download(app.clone(), url).await?;
        ids.push(id);
    }
    Ok(ids)
}

#[tauri::command]
pub async fn cancel_download(app: tauri::AppHandle, id: String) -> Result<(), String> {
    let state = app.state::<DownloadState>();
    // Get PID then drop lock before acquiring cancelled lock (avoid deadlock)
    let pid = {
        let map = state.children.lock().await;
        map.get(&id).copied()
    };
    if let Some(pid) = pid {
        state.cancelled.lock().await.insert(id);
        kill_process_tree(pid)?;
        Ok(())
    } else {
        Err("download not found or already finished".to_string())
    }
}

#[cfg(test)]
mod cookie_test_classification {
    use super::classify_cookie_failure;

    #[test]
    fn recognises_windows_app_bound_encryption() {
        // What Chromium browsers on Windows actually produce.
        assert_eq!(
            classify_cookie_failure(
                "WARNING: [Cookies] Failed to decrypt with DPAPI. See https://github.com/yt-dlp/yt-dlp/issues/7271"
            ),
            "decrypt_failed"
        );
        assert_eq!(
            classify_cookie_failure("ERROR: failed to decrypt cookie (AES-GCM)"),
            "decrypt_failed"
        );
    }

    #[test]
    fn recognises_a_missing_cookie_store() {
        assert_eq!(
            classify_cookie_failure("ERROR: could not find chrome cookies database"),
            "not_found"
        );
    }

    #[test]
    fn recognises_the_bot_check() {
        assert_eq!(
            classify_cookie_failure("ERROR: Sign in to confirm you are not a bot"),
            "blocked"
        );
    }

    #[test]
    fn falls_back_to_a_generic_error() {
        assert_eq!(classify_cookie_failure("ERROR: something else"), "error");
        assert_eq!(classify_cookie_failure(""), "error");
    }
}
