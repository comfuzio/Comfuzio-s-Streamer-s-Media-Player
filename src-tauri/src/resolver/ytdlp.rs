//! Thin async wrapper around the bundled `yt-dlp` sidecar.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use tokio::process::Command;

use crate::error::{AppError, AppResult};
use crate::persistence::settings::SettingsStore;

const METADATA_TIMEOUT: Duration = Duration::from_secs(45);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// YouTube intermittently answers 403 on media URLs; a fresh extraction usually works.
const DOWNLOAD_ATTEMPTS: u32 = 3;
/// JavaScript runtimes yt-dlp can use for YouTube extraction, preferred first
/// (yt-dlp's `--js-runtimes` name, executable name).
const JS_RUNTIMES: &[(&str, &str)] = &[("deno", "deno"), ("node", "node"), ("bun", "bun"), ("quickjs", "qjs")];

/// Audio-only formats our decoder (Symphonia) understands, best first.
/// YouTube's AAC (`m4a`, itag 140 / 141 for Premium) is the reliable choice.
pub const AUDIO_FORMAT: &str =
    "bestaudio[ext=m4a]/bestaudio[acodec^=mp4a]/bestaudio[ext=mp3]/bestaudio[acodec=flac]/bestaudio[acodec=vorbis]";

#[derive(Debug, Clone, Deserialize)]
pub struct YtVideo {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    /// Present on YouTube Music / auto-generated "Topic" uploads.
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub artists: Option<Vec<String>>,
    #[serde(default)]
    pub track: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub is_live: Option<bool>,
    #[serde(default)]
    pub live_status: Option<String>,
}

impl YtVideo {
    pub fn is_live(&self) -> bool {
        self.is_live == Some(true) || matches!(self.live_status.as_deref(), Some("is_live" | "is_upcoming"))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct YtSearchEntry {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub live_status: Option<String>,
}

impl YtSearchEntry {
    pub fn is_live(&self) -> bool {
        matches!(self.live_status.as_deref(), Some("is_live" | "is_upcoming"))
    }

    pub fn channel_name(&self) -> &str {
        self.channel.as_deref().or(self.uploader.as_deref()).unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    entries: Vec<YtSearchEntry>,
}

/// Placeholder titles YouTube uses for playlist entries that cannot be played.
fn is_unavailable(e: &YtSearchEntry) -> bool {
    matches!(e.title.as_deref(), Some("[Private video]" | "[Deleted video]" | "[Unavailable video]"))
}

pub fn watch_url(video_id: &str) -> String {
    format!("https://www.youtube.com/watch?v={video_id}")
}

pub fn thumbnail_url(video_id: &str) -> String {
    format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")
}

pub struct YtDlp {
    settings: Arc<SettingsStore>,
}

impl YtDlp {
    pub fn new(settings: Arc<SettingsStore>) -> Self {
        Self { settings }
    }

    /// Resolution order: explicit setting -> sidecar next to our executable -> PATH.
    pub fn binary(&self) -> AppResult<PathBuf> {
        if let Some(custom) = self.settings.get().youtube.yt_dlp_path {
            let p = PathBuf::from(custom);
            return if p.is_file() {
                Ok(p)
            } else {
                Err(AppError::YtDlp(format!("configured yt-dlp path does not exist: {}", p.display())))
            };
        }
        if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
            let sidecar = dir.join(exe_name("yt-dlp"));
            if sidecar.is_file() {
                return Ok(sidecar);
            }
        }
        find_on_path("yt-dlp")
            .ok_or_else(|| AppError::YtDlp("yt-dlp executable not found (sidecar missing and not on PATH)".into()))
    }

    fn command(&self) -> AppResult<Command> {
        let mut cmd = Command::new(self.binary()?);
        cmd.kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(["--ignore-config", "--no-color"]);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let yt = self.settings.get().youtube;
        if let Some(file) = &yt.cookies_file {
            cmd.arg("--cookies").arg(file);
        } else if let Some(browser) = &yt.cookies_from_browser {
            cmd.arg("--cookies-from-browser").arg(browser);
        }
        // Without a JS runtime yt-dlp falls back to YouTube clients whose media
        // URLs often answer 403, so use one found on PATH when none is configured.
        if let Some(rt) = yt.js_runtimes.as_deref().or(detected_js_runtime()) {
            cmd.arg("--js-runtimes").arg(rt);
        }
        Ok(cmd)
    }

    async fn run(&self, mut cmd: Command, timeout: Duration) -> AppResult<Vec<u8>> {
        let child = cmd.spawn().map_err(|e| AppError::YtDlp(format!("failed to start yt-dlp: {e}")))?;
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| AppError::YtDlp(format!("timed out after {}s", timeout.as_secs())))??;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        if output.status.success() {
            if !stderr.is_empty() {
                tracing::debug!(%stderr, "yt-dlp warnings");
            }
            Ok(output.stdout)
        } else {
            tracing::warn!(%stderr, "yt-dlp failed");
            Err(AppError::YtDlp(summarize_stderr(&output.stderr)))
        }
    }

    async fn run_json<T: DeserializeOwned>(&self, args: &[&str], timeout: Duration) -> AppResult<T> {
        let mut cmd = self.command()?;
        cmd.args(args);
        let stdout = self.run(cmd, timeout).await?;
        serde_json::from_slice(&stdout).map_err(|e| AppError::YtDlp(format!("unexpected output: {e}")))
    }

    pub async fn version(&self) -> AppResult<String> {
        let mut cmd = self.command()?;
        cmd.arg("--version");
        let out = self.run(cmd, Duration::from_secs(20)).await?;
        Ok(String::from_utf8_lossy(&out).trim().to_owned())
    }

    pub async fn video(&self, video_id: &str) -> AppResult<YtVideo> {
        let url = watch_url(video_id);
        self.run_json(&["-J", "--no-playlist", "--skip-download", "--", &url], METADATA_TIMEOUT).await
    }

    /// Fast flat search (no per-video extraction).
    pub async fn search(&self, query: &str, limit: u8) -> AppResult<Vec<YtSearchEntry>> {
        let q = format!("ytsearch{}:{}", limit.clamp(1, 20), query);
        let res: SearchResult = self.run_json(&["-J", "--flat-playlist", "--", &q], METADATA_TIMEOUT).await?;
        Ok(res.entries.into_iter().filter(|e| crate::resolver::input::is_youtube_id(&e.id)).collect())
    }

    /// Lists a playlist's videos (flat: no per-video extraction). Returns (title, entries).
    pub async fn playlist(&self, list_id: &str) -> AppResult<(String, Vec<YtSearchEntry>)> {
        // Auto-generated mixes ("RD" + seed video id) are only listable through a watch URL.
        let url = match list_id.strip_prefix("RD").filter(|seed| crate::resolver::input::is_youtube_id(seed)) {
            Some(seed) => format!("https://www.youtube.com/watch?v={seed}&list={list_id}"),
            None => format!("https://www.youtube.com/playlist?list={list_id}"),
        };
        let res: SearchResult = self.run_json(&["-J", "--flat-playlist", "--", &url], Duration::from_secs(180)).await?;
        let entries = res
            .entries
            .into_iter()
            .filter(|e| crate::resolver::input::is_youtube_id(&e.id) && !is_unavailable(e))
            .collect();
        Ok((res.title.unwrap_or_else(|| "YouTube playlist".into()), entries))
    }

    /// Downloads the best decodable audio-only stream into `dir` and returns the file path.
    /// Transient failures (YouTube's intermittent 403s, 5xx) are retried.
    pub async fn download_audio(&self, video_id: &str, dir: &Path) -> AppResult<PathBuf> {
        let mut attempt = 1;
        loop {
            match self.download_audio_once(video_id, dir).await {
                Err(AppError::YtDlp(msg)) if attempt < DOWNLOAD_ATTEMPTS && is_transient(&msg) => {
                    tracing::warn!(video_id, attempt, %msg, "yt-dlp download failed, retrying");
                    tokio::time::sleep(Duration::from_secs(2 * u64::from(attempt))).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    async fn download_audio_once(&self, video_id: &str, dir: &Path) -> AppResult<PathBuf> {
        let template = dir.join("%(id)s.%(ext)s");
        let url = watch_url(video_id);
        let mut cmd = self.command()?;
        cmd.args(["-f", AUDIO_FORMAT, "--no-playlist", "--no-mtime", "--no-progress", "--no-simulate"])
            .args(["--print", "after_move:filepath", "-o"])
            .arg(&template)
            .args(["--", &url]);
        let stdout = self.run(cmd, DOWNLOAD_TIMEOUT).await?;
        let path = String::from_utf8_lossy(&stdout)
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| AppError::YtDlp("download finished without reporting a file".into()))?;
        if path.is_file() {
            Ok(path)
        } else {
            Err(AppError::YtDlp(format!("downloaded file missing: {}", path.display())))
        }
    }
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let exe = exe_name(name);
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(&exe)).find(|p| p.is_file())
}

/// First JS runtime found on PATH, as a `--js-runtimes` value (`name:path`). Looked up once.
fn detected_js_runtime() -> Option<&'static str> {
    static DETECTED: OnceLock<Option<String>> = OnceLock::new();
    DETECTED
        .get_or_init(|| {
            let found = JS_RUNTIMES
                .iter()
                .find_map(|(runtime, exe)| find_on_path(exe).map(|p| format!("{runtime}:{}", p.display())));
            match &found {
                Some(rt) => tracing::info!(runtime = %rt, "yt-dlp JS runtime"),
                None => tracing::warn!(
                    "no JavaScript runtime (deno, node, bun, qjs) found on PATH; YouTube downloads may fail with HTTP 403. Install deno or set Settings > yt-dlp JS runtimes"
                ),
            }
            found
        })
        .as_deref()
}

/// Failures worth retrying with a fresh extraction.
fn is_transient(msg: &str) -> bool {
    msg.contains("HTTP Error 403") || msg.contains("HTTP Error 5")
}

/// Reduces yt-dlp stderr to its most relevant line.
fn summarize_stderr(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .rev()
        .find(|l| l.contains("ERROR"))
        .or_else(|| text.lines().rev().find(|l| !l.trim().is_empty() && !l.trim_start().starts_with("WARNING:")))
        .unwrap_or("unknown error");
    line.trim().trim_start_matches("ERROR:").trim().chars().take(300).collect()
}
