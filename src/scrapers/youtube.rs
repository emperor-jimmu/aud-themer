use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::{ThemeScraper, ThemeSource};
use crate::config::Config;
use crate::subprocess::{RunError, run_captured};
use crate::utils::sanitize_for_subprocess;

/// The yt-dlp argv for a metadata search, built as a pure value (testable).
#[must_use]
pub fn ytdlp_search_args(safe_query: &str, cookies_browser: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "--dump-json".to_string(),
        "--skip-download".into(),
        "--default-search".into(),
        "ytsearch1".into(),
    ];
    if let Some(browser) = cookies_browser {
        args.push("--cookies-from-browser".into());
        args.push(browser.into());
    }
    args.push(safe_query.into());
    args
}

/// Bail message when stderr shows a DPAPI-locked cookie store.
///
/// Chrome encrypts its cookie DB with Windows DPAPI and locks it while
/// running; no other query can succeed, so the source must fail loudly.
/// See https://github.com/yt-dlp/yt-dlp/issues/10927
#[must_use]
pub fn dpapi_fatal_message(stderr: &str) -> Option<String> {
    stderr.contains("Failed to decrypt with DPAPI").then(|| {
        "yt-dlp cannot decrypt Chrome cookies (DPAPI error). \
         Close Chrome and retry, or use --cookies-from-browser edge/firefox, \
         or disable cookies with --no-cookies. \
         See https://github.com/yt-dlp/yt-dlp/issues/10927"
            .to_string()
    })
}

#[derive(Debug, Deserialize, Serialize)]
struct VideoInfo {
    duration: Option<f64>,
    title: Option<String>,
    id: Option<String>,
}

#[derive(Default)]
pub struct YouTubeScraper {
    cookies_from_browser: Option<String>,
}

impl YouTubeScraper {
    /// Create a new `YouTubeScraper` instance
    #[must_use]
    pub fn new() -> Self {
        Self {
            cookies_from_browser: None,
        }
    }

    /// Create a new `YouTubeScraper` with browser cookie extraction
    #[must_use]
    pub fn with_cookies_from_browser(browser: Option<String>) -> Self {
        Self {
            cookies_from_browser: browser,
        }
    }

    /// Generate search query variations for a show
    #[must_use]
    pub fn generate_search_queries(show_name: &str) -> Vec<String> {
        vec![
            format!("{} theme song", show_name),
            format!("{} opening theme", show_name),
            format!("{} intro theme", show_name),
            format!("{} main theme", show_name),
            format!("{} title sequence", show_name),
            format!("{} op theme", show_name),
        ]
    }

    /// Check if video duration is acceptable (≤ 600 seconds)
    #[must_use]
    pub fn is_duration_acceptable(duration_secs: f64) -> bool {
        duration_secs <= Config::MAX_VIDEO_DURATION_SEC as f64
    }

    async fn search_youtube(&self, query: &str) -> Result<Option<VideoInfo>> {
        tracing::info!("[YouTube] Searching for: {}", query);

        // Sanitize query for subprocess
        let safe_query =
            sanitize_for_subprocess(query, 200).context("Failed to sanitize search query")?;

        // Use yt-dlp to search and get video info
        let args = ytdlp_search_args(&safe_query, self.cookies_from_browser.as_deref());
        let output = match run_captured("yt-dlp", &args, Some(Config::DOWNLOAD_TIMEOUT_SEC)).await {
            Ok(output) => output,
            // A stalled search is skipped like any other failed query; only a
            // missing binary is fatal enough to abort the whole source.
            Err(RunError::Timeout { secs, .. }) => {
                tracing::warn!(
                    "[YouTube] Search timed out after {secs}s for query: {}",
                    query
                );
                return Ok(None);
            }
            Err(err) => return Err(err).context("Failed to execute yt-dlp"),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!("[YouTube] Search failed: {}", stderr);

            if let Some(message) = dpapi_fatal_message(&stderr) {
                anyhow::bail!("{message}");
            }

            return Ok(None);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);

        // Parse JSON output
        let video_info: VideoInfo =
            serde_json::from_str(&stdout).context("Failed to parse yt-dlp JSON output")?;

        if let Some(ref title) = video_info.title {
            tracing::info!("[YouTube] Found video: {}", title);
        }
        if let Some(duration) = video_info.duration {
            tracing::info!("[YouTube] Video duration: {:.1}s", duration);
        }

        Ok(Some(video_info))
    }
}

#[async_trait]
impl ThemeScraper for YouTubeScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[YouTube] Starting search for: {}", show_name);

        let queries = Self::generate_search_queries(show_name);
        tracing::info!("[YouTube] Generated {} search queries", queries.len());

        // Collect every acceptable candidate (ADR-0001): the fetcher tries them
        // in order, replacing the old interleaved search/download fallback.
        let mut sources = Vec::new();

        for (idx, query) in queries.iter().enumerate() {
            tracing::info!(
                "[YouTube] Trying query {}/{}: {}",
                idx + 1,
                queries.len(),
                query
            );

            // Search for video
            let Some(video_info) = self.search_youtube(query).await? else {
                tracing::info!("[YouTube] No results for query: {}", query);
                continue;
            };

            // Check duration
            if let Some(duration) = video_info.duration
                && !Self::is_duration_acceptable(duration)
            {
                tracing::warn!(
                    "[YouTube] Video duration {:.1}s exceeds maximum {}s, skipping",
                    duration,
                    Config::MAX_VIDEO_DURATION_SEC
                );
                continue; // Try next query
            }

            // Get video ID
            let Some(video_id) = video_info.id else {
                tracing::warn!("[YouTube] Video info missing ID");
                continue;
            };

            sources.push(ThemeSource::YouTube { video_id });
        }

        if sources.is_empty() {
            tracing::info!("[YouTube] All search queries exhausted, no suitable video found");
        }

        Ok(sources)
    }

    fn source_name(&self) -> &'static str {
        "YouTube"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_args_pin_the_flags() {
        let args = ytdlp_search_args("sunny theme song", Some("chrome"));
        assert_eq!(
            args,
            vec![
                "--dump-json",
                "--skip-download",
                "--default-search",
                "ytsearch1",
                "--cookies-from-browser",
                "chrome",
                "sunny theme song",
            ]
        );
    }

    #[test]
    fn search_args_omit_cookies_when_unset() {
        let args = ytdlp_search_args("q", None);
        assert!(!args.iter().any(|a| a.contains("cookies")));
    }

    #[test]
    fn dpapi_detected_from_real_stderr() {
        let stderr = "ERROR: Unable to extract: Failed to decrypt with DPAPI. See https://...";
        let message = dpapi_fatal_message(stderr).expect("DPAPI must be classified fatal");
        assert!(message.contains("Close Chrome"));
        assert!(dpapi_fatal_message("ERROR: HTTP Error 404: Not Found").is_none());
    }
}
