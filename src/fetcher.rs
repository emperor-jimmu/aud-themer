use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use crate::config::{Config, USER_AGENT};
use crate::ffmpeg::convert_audio;
use crate::scrapers::ThemeSource;
use crate::utils::validate_file_size;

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

        // Stream to a temp file next to the output; the final file only ever
        // appears via rename, so failures leave no partial theme behind.
        let temp_path = output_path.with_extension("tmp");
        let mut file = fs::File::create(&temp_path)
            .await
            .context("Failed to create temp file")?;

        let mut stream = response.bytes_stream();
        let mut total_bytes: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("Failed to read media chunk")?;
            total_bytes += chunk.len() as u64;
            file.write_all(&chunk)
                .await
                .context("Failed to write media chunk")?;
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

        let mut cmd = Command::new("yt-dlp");
        cmd.arg("--extract-audio")
            .arg("--audio-format")
            .arg("mp3")
            .arg("--audio-quality")
            .arg("0") // Best quality
            .arg("--output")
            .arg(temp_str);

        if let Some(browser) = &self.cookies_from_browser {
            cmd.arg("--cookies-from-browser").arg(browser);
        }

        let result = timeout(
            Duration::from_secs(Config::DOWNLOAD_TIMEOUT_SEC),
            cmd.arg(&url)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output(),
        )
        .await
        .context("yt-dlp download timed out")?
        .context("Failed to execute yt-dlp for download")?;

        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            remove_silently(&temp_path).await;
            remove_silently(&temp_path.with_extension("mp3")).await;
            remove_silently(&temp_path.with_extension("webm")).await;
            anyhow::bail!("yt-dlp download failed: {stderr}");
        }

        // Depending on the source format yt-dlp leaves .mp3 or .webm at the stem.
        let mp3_path = temp_path.with_extension("mp3");
        let webm_path = temp_path.with_extension("webm");
        let produced = if mp3_path.exists() {
            mp3_path
        } else if webm_path.exists() {
            webm_path
        } else {
            anyhow::bail!("yt-dlp produced no audio file");
        };

        if produced.extension().is_some_and(|ext| ext == "webm") {
            let converted = convert_audio(&produced, output_path, Config::AUDIO_BITRATE)
                .await
                .context("Failed to convert webm to MP3");
            remove_silently(&produced).await;
            converted?;
        } else {
            fs::rename(&produced, output_path)
                .await
                .context("Failed to place theme file")?;
        }

        let size = fs::metadata(output_path)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        validate_output(output_path, size).await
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
