use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::{ThemeScraper, ThemeSource};
use crate::config::Config;
use crate::subprocess::{RunError, run_captured};
use crate::utils::sanitize_for_subprocess;

/// The yt-dlp argv for a metadata search, built as a pure value (testable).
/// Searches the plain results URL, not the `ytsearch:`/`--default-search`
/// prefix: that endpoint is bot-throttled and can silently return zero hits
/// for queries that the results page answers with hundreds (live, 2026-12).
/// Flat-playlist keeps it listing-only — no per-result player extraction —
/// and the search UI's entries carry id/title/duration, all we need.
#[must_use]
pub fn ytdlp_search_args(safe_query: &str, cookies_browser: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "--dump-json".to_string(),
        "--skip-download".into(),
        "--flat-playlist".into(),
    ];
    if let Some(browser) = cookies_browser {
        args.push("--cookies-from-browser".into());
        args.push(browser.into());
    }
    args.push(format!(
        "https://www.youtube.com/results?search_query={}",
        urlencoding::encode(safe_query)
    ));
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
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

/// Pick the first per-video document from `--dump-json` stdout.
///
/// A search is a playlist to yt-dlp: it prints one JSON line per video, then a
/// trailing `"type":"playlist"` object; a zero-hit search prints only the
/// playlist (or nothing). Returns `None` when no video document exists.
fn parse_video_json(stdout: &str) -> Option<VideoInfo> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<VideoInfo>(line).ok())
        .find(|v| v.kind.as_deref() != Some("playlist") && v.id.is_some())
}

#[derive(Default)]
pub struct YouTubeScraper {
    cookies_from_browser: Option<String>,
}

/// Per-query search result: a video, an answered-but-empty search, or a
/// timed-out one. The caller counts timeouts: a fully throttled network
/// should cost two probes, not six.
enum SearchOutcome {
    Found(VideoInfo),
    Empty,
    TimedOut,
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

    /// Pure: queries with the release year tried first. Generic show names
    /// get personalized into junk by YouTube ("Ironheart" -> cover songs);
    /// "Ironheart 2025 theme song" finds the real opening.
    #[must_use]
    pub fn search_queries_for(show_name: &str, year: Option<&str>) -> Vec<String> {
        let mut queries = Self::generate_search_queries(show_name);
        if let Some(year) = year {
            queries.insert(0, format!("{show_name} {year} theme song"));
        }
        queries
    }

    /// Check if video duration is acceptable (≤ 600 seconds)
    #[must_use]
    pub fn is_duration_acceptable(duration_secs: f64) -> bool {
        duration_secs <= Config::MAX_VIDEO_DURATION_SEC as f64
    }

    async fn search_youtube(&self, query: &str) -> Result<SearchOutcome> {
        tracing::info!("[YouTube] Searching for: {}", query);

        // Sanitize query for subprocess
        let safe_query =
            sanitize_for_subprocess(query, 200).context("Failed to sanitize search query")?;

        // Use yt-dlp to search and get video info
        let args = ytdlp_search_args(&safe_query, self.cookies_from_browser.as_deref());
        let output = match run_captured("yt-dlp", &args, Some(Config::YT_SEARCH_TIMEOUT_SEC)).await
        {
            Ok(output) => output,
            // A stalled search is counted by the caller; only a missing
            // binary is fatal enough to abort the whole source.
            Err(RunError::Timeout { secs, .. }) => {
                tracing::warn!(
                    "[YouTube] Search timed out after {secs}s for query: {}",
                    query
                );
                return Ok(SearchOutcome::TimedOut);
            }
            Err(err) => return Err(err).context("Failed to execute yt-dlp"),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!("[YouTube] Search failed: {}", stderr);

            if let Some(message) = dpapi_fatal_message(&stderr) {
                anyhow::bail!("{message}");
            }

            return Ok(SearchOutcome::Empty);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);

        // yt-dlp -j emits multiple JSON documents for a search; take the video.
        let Some(video_info) = parse_video_json(&stdout) else {
            tracing::warn!("[YouTube] No video in yt-dlp output for query: {}", query);
            return Ok(SearchOutcome::Empty);
        };

        if let Some(title) = &video_info.title {
            tracing::info!("[YouTube] Found video: {}", title);
        }
        if let Some(duration) = video_info.duration {
            tracing::info!("[YouTube] Video duration: {:.1}s", duration);
        }

        Ok(SearchOutcome::Found(video_info))
    }
}

#[async_trait]
impl ThemeScraper for YouTubeScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        self.hunt(show_name, None).await
    }

    async fn find_theme_with_year(
        &self,
        show_name: &str,
        year: Option<&str>,
    ) -> Result<Vec<ThemeSource>> {
        self.hunt(show_name, year).await
    }

    fn source_name(&self) -> &'static str {
        "YouTube"
    }
}

impl YouTubeScraper {
    async fn hunt(&self, show_name: &str, year: Option<&str>) -> Result<Vec<ThemeSource>> {
        tracing::info!("[YouTube] Starting search for: {}", show_name);

        let queries = Self::search_queries_for(show_name, year);
        tracing::info!("[YouTube] Generated {} search queries", queries.len());

        // Collect every acceptable candidate (ADR-0001): the fetcher tries them
        // in order, replacing the old interleaved search/download fallback.
        let mut sources = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();
        let mut timeouts = 0u32;

        for (idx, query) in queries.iter().enumerate() {
            tracing::info!(
                "[YouTube] Trying query {}/{}: {}",
                idx + 1,
                queries.len(),
                query
            );

            // Search for video
            let video_info = match self.search_youtube(query).await? {
                SearchOutcome::Found(info) => info,
                SearchOutcome::Empty => {
                    tracing::info!("[YouTube] No results for query: {}", query);
                    continue;
                }
                SearchOutcome::TimedOut => {
                    timeouts += 1;
                    if timeouts >= 2 {
                        tracing::warn!(
                            "[YouTube] {timeouts} searches timed out; stopping the query ladder"
                        );
                        break;
                    }
                    continue;
                }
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

            // Different queries frequently return the same top hit; the
            // priority list only needs one attempt per video.
            if seen_ids.insert(video_id.clone()) {
                sources.push(ThemeSource::YouTube { video_id });
            }

            // Two distinct candidates balance latency against personalization
            // noise: cookie-driven search can bury the real theme under a
            // similarly-named video, so one more query is worth ~25 s.
            if sources.len() >= 2 {
                break;
            }
        }

        if sources.is_empty() {
            tracing::info!("[YouTube] All search queries exhausted, no suitable video found");
        }

        Ok(sources)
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
                "--flat-playlist",
                "--cookies-from-browser",
                "chrome",
                "https://www.youtube.com/results?search_query=sunny%20theme%20song",
            ]
        );
    }

    #[test]
    fn search_args_omit_cookies_when_unset() {
        let args = ytdlp_search_args("q", None);
        assert!(!args.iter().any(|a| a.contains("cookies")));
    }

    #[test]
    fn year_query_leads_the_ladder_when_known() {
        let queries = YouTubeScraper::search_queries_for("Ironheart", Some("2025"));
        assert_eq!(queries[0], "Ironheart 2025 theme song");
        assert_eq!(
            YouTubeScraper::search_queries_for("Ironheart", None),
            YouTubeScraper::generate_search_queries("Ironheart")
        );
    }

    #[test]
    fn dpapi_detected_from_real_stderr() {
        let stderr = "ERROR: Unable to extract: Failed to decrypt with DPAPI. See https://...";
        let message = dpapi_fatal_message(stderr).expect("DPAPI must be classified fatal");
        assert!(message.contains("Close Chrome"));
        assert!(dpapi_fatal_message("ERROR: HTTP Error 404: Not Found").is_none());
    }

    #[test]
    fn parses_video_line_over_trailing_playlist() {
        let video = r#"{"type":"video","id":"jkd__a6WmS4","title":"91 Days OP","duration":92.5}"#;
        let playlist =
            r#"{"type":"playlist","id":"1:91 days theme song","title":"search","entries":null}"#;
        let info = parse_video_json(&format!("{video}\n{playlist}\n"))
            .expect("video document must be picked");
        assert_eq!(info.id.as_deref(), Some("jkd__a6WmS4"));
        assert_eq!(info.duration, Some(92.5));
    }

    #[test]
    fn parses_flat_search_entry_line() {
        // Trimmed real `--flat-playlist --dump-json` search result (2026-12).
        let entry = r#"{"_type": "url", "ie_key": "Youtube", "id": "jkd__a6WmS4", "title": "91 Days - Opening | Signal", "duration": 100}"#;
        let info = parse_video_json(entry).expect("flat entry must parse as the video");
        assert_eq!(info.id.as_deref(), Some("jkd__a6WmS4"));
        assert_eq!(info.duration, Some(100.0));
    }

    #[test]
    fn playlist_only_output_is_no_results() {
        let playlist = r#"{"type":"playlist","id":"1:query","entries":null}"#;
        assert!(parse_video_json(&format!("{playlist}\n")).is_none());
    }

    #[test]
    fn empty_output_is_no_results() {
        assert!(parse_video_json("").is_none());
    }
}
