use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use super::{ThemeScraper, ThemeSource};
use crate::config::Config;
use crate::fetcher::api_client;
use crate::retry::retry_with_backoff;

const API_BASE_URL: &str = "https://api.animethemes.moe";

#[derive(Debug, Deserialize, Serialize, Clone)]
struct AnimeThemesResponse {
    anime: Vec<Anime>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Anime {
    pub name: String,
    #[serde(rename = "animethemes")]
    pub anime_themes: Vec<AnimeTheme>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AnimeTheme {
    #[serde(rename = "type")]
    pub theme_type: String,
    pub slug: String,
    #[serde(rename = "animethemeentries")]
    pub entries: Vec<ThemeEntry>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ThemeEntry {
    pub videos: Vec<Video>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Video {
    pub link: String,
}

pub struct AnimeThemesScraper {
    client: Client,
}

impl AnimeThemesScraper {
    /// Create a new `AnimeThemesScraper` instance
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: api_client(),
        }
    }

    /// Select the best matching anime from search results
    #[must_use]
    pub fn select_best_match<'a>(anime_list: &'a [Anime], query: &str) -> Option<&'a Anime> {
        if anime_list.is_empty() {
            return None;
        }

        let query_lower = query.to_lowercase();
        anime_list.iter().max_by(|a, b| {
            let score_a = strsim::jaro_winkler(&a.name.to_lowercase(), &query_lower);
            let score_b = strsim::jaro_winkler(&b.name.to_lowercase(), &query_lower);
            score_a
                .partial_cmp(&score_b)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    }

    /// Select the best theme based on priority: OP1 > OP > first available
    #[must_use]
    pub fn select_best_theme(themes: &[AnimeTheme]) -> Option<&AnimeTheme> {
        if themes.is_empty() {
            return None;
        }

        // Priority 1: Look for OP1
        if let Some(theme) = themes.iter().find(|t| t.slug.to_uppercase() == "OP1") {
            return Some(theme);
        }

        // Priority 2: Look for any OP
        if let Some(theme) = themes.iter().find(|t| t.theme_type.to_uppercase() == "OP") {
            return Some(theme);
        }

        // Priority 3: Return first theme
        Some(&themes[0])
    }

    /// Extract video URL from theme
    fn extract_video_url(theme: &AnimeTheme) -> Option<String> {
        theme
            .entries
            .first()
            .and_then(|entry| entry.videos.first())
            .map(|video| video.link.clone())
    }

    async fn search_anime(&self, show_name: &str) -> Result<Option<Anime>> {
        let url = format!(
            "{}/anime?filter[name]={}&include=animethemes.animethemeentries.videos",
            API_BASE_URL,
            urlencoding::encode(show_name)
        );

        tracing::info!("[AnimeThemes] API request: {}", url);

        let response = retry_with_backoff(
            Config::MAX_RETRY_ATTEMPTS,
            Config::RETRY_BACKOFF_FACTOR,
            1000,
            || async {
                self.client
                    .get(&url)
                    .send()
                    .await
                    .context("Failed to send request to AnimeThemes API")
            },
        )
        .await?;

        let status = response.status();
        tracing::info!("[AnimeThemes] API response status: {}", status);

        if !status.is_success() {
            tracing::warn!("[AnimeThemes] API returned non-success status: {}", status);
            return Ok(None);
        }

        let data: AnimeThemesResponse = response
            .json()
            .await
            .context("Failed to parse AnimeThemes API response")?;

        tracing::info!("[AnimeThemes] Found {} anime results", data.anime.len());

        let best_match = Self::select_best_match(&data.anime, show_name);

        if let Some(anime) = best_match {
            tracing::info!(
                "[AnimeThemes] Best match: {} (with {} themes)",
                anime.name,
                anime.anime_themes.len()
            );
        } else {
            tracing::info!("[AnimeThemes] No matching anime found for: {}", show_name);
        }

        Ok(best_match.cloned())
    }
}

impl Default for AnimeThemesScraper {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ThemeScraper for AnimeThemesScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[AnimeThemes] Starting search for: {}", show_name);

        // Search for anime
        let Some(anime) = self.search_anime(show_name).await? else {
            tracing::info!("[AnimeThemes] No anime found for: {}", show_name);
            return Ok(Vec::new());
        };

        // Select best theme
        let Some(theme) = Self::select_best_theme(&anime.anime_themes) else {
            tracing::warn!("[AnimeThemes] No suitable theme found for: {}", anime.name);
            return Ok(Vec::new());
        };

        tracing::info!(
            "[AnimeThemes] Selected theme: {} ({})",
            theme.slug,
            theme.theme_type
        );

        // Extract video URL
        let Some(video_url) = Self::extract_video_url(theme) else {
            tracing::warn!("[AnimeThemes] No video URL found for theme: {}", theme.slug);
            return Ok(Vec::new());
        };

        tracing::info!("[AnimeThemes] Video URL: {}", video_url);

        Ok(vec![ThemeSource::Http {
            url: video_url,
            referer: Some("https://animethemes.moe/"),
        }])
    }

    fn source_name(&self) -> &'static str {
        "AnimeThemes"
    }
}
