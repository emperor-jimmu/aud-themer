use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::{Config, USER_AGENT};
use crate::ffmpeg::convert_audio;
use crate::scrapers::ThemeSource;
use crate::subprocess::run_captured;
use crate::utils::validate_file_size;

/// One-line download progress; plain byte count when the server omits
/// Content-Length. Pure so tests pin the format without a terminal.
#[must_use]
fn progress_line(downloaded: u64, total: Option<u64>) -> String {
    const WIDTH: usize = 20;
    let mb = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
    match total.filter(|total| *total > 0) {
        Some(total) => {
            let ratio = (downloaded.min(total) as f64 / total as f64).clamp(0.0, 1.0);
            let filled = (ratio * WIDTH as f64).round() as usize;
            format!(
                "  ⬇ [{}{}] {:>3}% {:.1}/{:.1} MB",
                "#".repeat(filled),
                "-".repeat(WIDTH - filled),
                (ratio * 100.0).round(),
                mb(downloaded),
                mb(total)
            )
        }
        None => format!("  ⬇ {:.1} MB", mb(downloaded)),
    }
}

/// yt-dlp's JS challenge solver is broken (stale release or no working JS
/// runtime): every YouTube candidate fails identically, so the fetcher
/// gives up on the source after the first occurrence instead of burning
/// another retry per remaining candidate.
#[derive(Debug, thiserror::Error)]
#[error(
    "yt-dlp cannot solve YouTube's JS challenge. Update yt-dlp (`yt-dlp -U` \
     or `winget upgrade --id yt-dlp.yt-dlp`): releases from 2026.11.23 fix \
     the November 2026 YouTube player changes. See https://github.com/yt-dlp/yt-dlp/wiki/EJS"
)]
pub struct ChallengeSolverUnavailable;

#[must_use]
fn has_challenge_solver_failure(stderr: &str) -> bool {
    stderr.contains("n challenge solving failed") || stderr.contains("Only images are available")
}

fn build_client(timeout_sec: u64) -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(Config::DEFAULT_TIMEOUT_SEC))
        .timeout(Duration::from_secs(timeout_sec))
        .user_agent(USER_AGENT.as_str())
        .build()
        .expect("Failed to build HTTP client")
}

static API_CLIENT: LazyLock<Client> = LazyLock::new(|| build_client(Config::DEFAULT_TIMEOUT_SEC));
static CDN_CLIENT: LazyLock<Client> =
    LazyLock::new(|| build_client(Config::CDN_DOWNLOAD_TIMEOUT_SEC));

/// Shared client for search/API requests, replacing the per-scraper copies
/// that had silently divergent timeouts.
#[must_use]
pub fn api_client() -> Client {
    API_CLIENT.clone()
}

/// The acquisition seam (ADR-0001): turns theme sources into a validated
/// theme file on disk. The real implementation is `ThemePipeline`.
#[async_trait]
pub trait ThemeFetcher: Send + Sync {
    /// Fetch the first workable source, in priority order.
    ///
    /// `Ok(())` guarantees `output_path` exists and passed size validation.
    /// An `Err` means no source could deliver a usable theme.
    async fn fetch(&self, sources: &[ThemeSource], output_path: &Path) -> Result<()>;
}

/// Deep implementation of `ThemeFetcher`: owns the CDN client, streaming to
/// a temp file, WAV/webm-vs-MP3 dispatch, ffmpeg conversion, size validation,
/// and the yt-dlp path.
pub struct ThemePipeline {
    cookies_from_browser: Option<String>,
}

impl ThemePipeline {
    #[must_use]
    pub fn new(cookies_from_browser: Option<String>) -> Self {
        Self {
            cookies_from_browser,
        }
    }

    async fn fetch_http(
        &self,
        url: &str,
        referer: Option<&'static str>,
        output_path: &Path,
    ) -> Result<()> {
        let mut request = CDN_CLIENT.get(url);
        if let Some(referer) = referer {
            // Hotlink guards expect Referer + matching Origin (no trailing slash).
            request = request
                .header("Referer", referer)
                .header("Origin", referer.trim_end_matches('/'));
        }

        let response = request.send().await.context("Failed to download media")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("Download failed: HTTP {status}");
        }

        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        // Refuse oversized rips from the header, before writing anything.
        let total_size = response.content_length();
        if let Some(size) = total_size
            && size > Config::MAX_THEME_FILE_BYTES
        {
            anyhow::bail!(
                "Media too large: {size} bytes exceeds the {} MB cap",
                Config::MAX_THEME_FILE_BYTES / 1_000_000
            );
        }

        // Stream to a temp file next to the output; the final file only ever
        // appears via rename, so failures leave no partial theme behind.
        let temp_path = output_path.with_extension("tmp");
        let mut file = fs::File::create(&temp_path)
            .await
            .context("Failed to create temp file")?;

        let mut stream = response.bytes_stream();
        let progress = std::io::stdout().is_terminal();
        let mut last_draw = Instant::now();
        let mut total_bytes: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("Failed to read media chunk")?;
            total_bytes += chunk.len() as u64;
            if total_bytes > Config::MAX_THEME_FILE_BYTES {
                drop(file);
                remove_silently(&temp_path).await;
                anyhow::bail!("Download exceeded the size cap; source skipped");
            }
            file.write_all(&chunk)
                .await
                .context("Failed to write media chunk")?;
            if progress && last_draw.elapsed() >= Duration::from_millis(100) {
                print!("\r{}", progress_line(total_bytes, total_size));
                let _ = std::io::stdout().flush();
                last_draw = Instant::now();
            }
        }
        if progress {
            // Hand the line back so the orchestrator's status line owns it.
            print!("\r{}\r", " ".repeat(60));
            let _ = std::io::stdout().flush();
        }
        drop(file);
        tracing::info!("[Fetcher] Downloaded {total_bytes} bytes ({content_type}) from {url}");

        let delivered = if needs_conversion(&content_type, &temp_path).await {
            convert_audio(&temp_path, output_path, Config::AUDIO_BITRATE)
                .await
                .context("Failed to convert media to MP3")
        } else {
            fs::rename(&temp_path, output_path)
                .await
                .context("Failed to place theme file")
        };

        // No-op once rename consumed the temp; cleans the conversion and
        // failure paths so no partial file survives a failed fetch.
        remove_silently(&temp_path).await;
        delivered?;

        validate_output(output_path, total_bytes).await
    }

    async fn fetch_youtube(&self, video_id: &str, output_path: &Path) -> Result<()> {
        let url = format!("https://www.youtube.com/watch?v={video_id}");
        // yt-dlp appends the extension to --output, so point it at a temp stem.
        let temp_path = output_path.with_extension("ytmp3");
        let temp_str = temp_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Invalid output path: non-UTF-8 characters"))?;

        let args = ytdlp_download_args(&url, temp_str, self.cookies_from_browser.as_deref());
        let result = match run_captured("yt-dlp", &args, Some(Config::DOWNLOAD_TIMEOUT_SEC)).await {
            Ok(result) => result,
            Err(err) => {
                remove_ytdlp_stems(&temp_path).await;
                return Err(anyhow::Error::new(err).context("yt-dlp download failed"));
            }
        };

        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            remove_ytdlp_stems(&temp_path).await;
            if has_challenge_solver_failure(&stderr) {
                return Err(ChallengeSolverUnavailable.into());
            }
            anyhow::bail!("yt-dlp download failed: {stderr}");
        }

        // yt-dlp appends the real extension to the literal --output name, so
        // `-x --audio-format mp3` on theme.ytmp3 lands theme.ytmp3.mp3 - not
        // theme.mp3. Check that first; also the with_extension forms in case
        // a build treats .ytmp3 as the extension.
        let candidates = [
            temp_path.with_extension("ytmp3.mp3"),
            temp_path.with_extension("mp3"),
            temp_path.with_extension("ytmp3.webm"),
            temp_path.with_extension("webm"),
        ];
        let produced = candidates.iter().find(|path| path.exists());
        let Some(produced) = produced else {
            // Some yt-dlp builds exit 0 with no output when the challenge
            // solver failed or the video is blocked; keep the stderr tail.
            let stderr = String::from_utf8_lossy(&result.stderr);
            remove_ytdlp_stems(&temp_path).await;
            if has_challenge_solver_failure(&stderr) {
                return Err(ChallengeSolverUnavailable.into());
            }
            anyhow::bail!("yt-dlp produced no audio file: {stderr}");
        };

        if !produced
            .extension()
            .is_some_and(|ext| ext == "mp3" || ext == "webm")
        {
            remove_ytdlp_stems(&temp_path).await;
            let stderr = String::from_utf8_lossy(&result.stderr);
            anyhow::bail!("yt-dlp produced no audio file: {stderr}");
        }

        let produced = produced.clone();
        let delivered = if produced.extension().is_some_and(|ext| ext == "webm") {
            convert_audio(&produced, output_path, Config::AUDIO_BITRATE)
                .await
                .context("Failed to convert webm to MP3")
        } else {
            fs::rename(&produced, output_path)
                .await
                .context("Failed to place theme file")
        };

        // Side artifacts (subtitles, leftovers) never belong in the library.
        remove_ytdlp_stems(&temp_path).await;
        delivered?;
        let size = fs::metadata(output_path)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        validate_output(output_path, size).await
    }
}

/// The yt-dlp argv for an audio download, built as a pure value (testable).
#[must_use]
pub fn ytdlp_download_args(
    video_url: &str,
    out_stem: &str,
    cookies_browser: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "--extract-audio".to_string(),
        "--audio-format".into(),
        "mp3".into(),
        "--audio-quality".into(),
        "0".into(), // Best quality
        "--output".into(),
        out_stem.into(),
    ];
    if let Some(browser) = cookies_browser {
        args.push("--cookies-from-browser".into());
        args.push(browser.into());
    }
    args.push(video_url.into());
    args
}

/// Remove every artifact yt-dlp may have left at the stem: the intermediate
/// file, compound-extension results (theme.ytmp3.mp3), and side files like
/// auto-subtitles (theme.ytmp3.en.srt) that must not linger in the library.
async fn remove_ytdlp_stems(stem: &Path) {
    // Only the intermediate stem family: theme.mp3 is the finished library
    // file (stem.with_extension("mp3") would clobber it).
    for ext in ["ytmp3", "ytmp3.mp3", "ytmp3.webm"] {
        remove_silently(&stem.with_extension(ext)).await;
    }
    if let Some(dir) = stem.parent()
        && let Ok(mut entries) = fs::read_dir(dir).await
    {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("theme.ytmp3.") {
                remove_silently(&entry.path()).await;
            }
        }
    }
}

/// Convert unless the bytes are already audio that survives as MP3.
/// Unknown/generic content types (e.g. octet-stream) take the direct path,
/// preserving the old TelevisionTunes behavior.
async fn needs_conversion(content_type: &str, path: &Path) -> bool {
    if content_type.contains("wav")
        || content_type.contains("webm")
        || content_type.starts_with("video")
    {
        return true;
    }
    is_wave_signature(path).await
}

async fn is_wave_signature(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path).await else {
        return false;
    };
    let mut head = [0u8; 12];
    match file.read_exact(&mut head).await {
        Ok(_) => &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE",
        Err(_) => false,
    }
}

async fn validate_output(output_path: &Path, downloaded_bytes: u64) -> Result<()> {
    if !validate_file_size(output_path, Config::MIN_FILE_SIZE_BYTES) {
        let _ = fs::remove_file(output_path).await;
        anyhow::bail!("Downloaded file too small ({downloaded_bytes} bytes)");
    }
    Ok(())
}

async fn remove_silently(path: &Path) {
    let _ = fs::remove_file(path).await;
}

#[async_trait]
impl ThemeFetcher for ThemePipeline {
    async fn fetch(&self, sources: &[ThemeSource], output_path: &Path) -> Result<()> {
        let mut last_error = None;

        for source in sources {
            let attempt = match source {
                ThemeSource::Http { url, referer } => {
                    self.fetch_http(url, *referer, output_path).await
                }
                ThemeSource::YouTube { video_id } => {
                    self.fetch_youtube(video_id, output_path).await
                }
            };
            match attempt {
                Ok(()) => return Ok(()),
                Err(err) => {
                    tracing::warn!("[Fetcher] {source:?} failed: {err:#}");
                    if err.downcast_ref::<ChallengeSolverUnavailable>().is_some() {
                        return Err(err);
                    }
                    last_error = Some(err);
                }
            }
        }

        match last_error {
            Some(err) => Err(err.context("All theme sources for this show failed")),
            None => anyhow::bail!("No theme sources to fetch"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_args_pin_the_flags() {
        let args = ytdlp_download_args(
            "https://www.youtube.com/watch?v=abc",
            "C:\\themes\\theme.ytmp3",
            Some("chrome"),
        );
        assert_eq!(
            args,
            vec![
                "--extract-audio",
                "--audio-format",
                "mp3",
                "--audio-quality",
                "0",
                "--output",
                "C:\\themes\\theme.ytmp3",
                "--cookies-from-browser",
                "chrome",
                "https://www.youtube.com/watch?v=abc",
            ]
        );
    }

    #[test]
    fn download_args_omit_cookies_when_unset() {
        let args = ytdlp_download_args("https://youtu.be/x", "out", None);
        assert!(!args.iter().any(|a| a.contains("cookies")));
    }

    #[tokio::test]
    async fn sweep_removes_compound_and_side_artifacts() {
        let dir = tempfile::TempDir::new().unwrap();
        let stem = dir.path().join("theme.ytmp3");
        for leftover in ["theme.ytmp3.mp3", "theme.ytmp3.webm", "theme.ytmp3.en.srt"] {
            std::fs::write(dir.path().join(leftover), b"x").unwrap();
        }
        std::fs::write(dir.path().join("theme.mp3"), b"keep").unwrap();

        remove_ytdlp_stems(&stem).await;

        for gone in ["theme.ytmp3.mp3", "theme.ytmp3.webm", "theme.ytmp3.en.srt"] {
            assert!(!dir.path().join(gone).exists(), "{gone} must be swept");
        }
        assert_eq!(
            std::fs::read(dir.path().join("theme.mp3")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn solver_failure_detected_from_real_stderr() {
        // Trimmed live yt-dlp stderr (2026-12, November player breakage).
        let stderr = "WARNING: [youtube] D0aZW94x5HM: n challenge solving failed: \
                      Some formats may be missing. Ensure you have a supported \
                      JavaScript runtime ... WARNING: Only images are available \
                      for download. ERROR: Requested format is not available";
        assert!(has_challenge_solver_failure(stderr));
        assert!(
            !has_challenge_solver_failure("ERROR: yt-dlp download failed: video unavailable"),
            "an ordinary download error must still allow other candidates"
        );
    }

    #[test]
    fn progress_line_formats_known_and_unknown_totals() {
        let half = progress_line(1_572_864, Some(3_145_728));
        assert!(
            half.contains("50%") && half.contains("##########"),
            "{half}"
        );
        assert!(half.contains("1.5/3.0 MB"), "{half}");

        let sizeless = progress_line(1_572_864, None);
        assert!(
            sizeless.contains("1.5 MB") && !sizeless.contains('%'),
            "{sizeless}"
        );

        // Overhitting the header must clamp, never panic or draw >100%.
        let over = progress_line(100_000_000, Some(3_145_728));
        assert!(over.contains("100%"), "{over}");

        let zero_total = progress_line(1_048_576, Some(0));
        assert_eq!(zero_total, sizeless.replace("1.5 MB", "1.0 MB"));
    }
}
