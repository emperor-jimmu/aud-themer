use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;

use super::{ThemeScraper, ThemeSource};
use crate::config::Config;
use crate::fetcher::api_client;
use crate::retry::retry_with_backoff;

const BASE_URL: &str = "https://televisiontunes.com";

/// Pure: the redesigned site's search endpoint (GET, exactly what the site's
/// own form submits). The old `search.php?q=` now returns a generic shell.
#[must_use]
pub fn search_url(show_name: &str) -> String {
    format!("{BASE_URL}/search?q={}", urlencoding::encode(show_name))
}

/// Pure: the site's player embeds each track's mp3 as the first `playInBar('...')`
/// argument in server-rendered HTML — there are no download anchors anymore.
/// On a show hub the first occurrence is the main theme; variants follow.
#[must_use]
pub fn select_audio(html: &str) -> Option<String> {
    let rest = html.split("playInBar('").nth(1)?;
    let path = rest.split('\'').next()?;
    if path.starts_with("/uploads/audio/") {
        Some(format!("{BASE_URL}{path}"))
    } else {
        None
    }
}

pub struct TvTunesScraper {
    client: Client,
}

impl TvTunesScraper {
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: api_client(),
        }
    }

    async fn get_text(&self, url: &str) -> Result<Option<String>> {
        let response = retry_with_backoff(
            Config::MAX_RETRY_ATTEMPTS,
            Config::RETRY_BACKOFF_FACTOR,
            1000,
            || async {
                self.client
                    .get(url)
                    .send()
                    .await
                    .with_context(|| format!("Failed to request {url}"))
            },
        )
        .await?;

        let status = response.status();
        if !status.is_success() {
            tracing::warn!("[TelevisionTunes] {url} returned status {status}");
            return Ok(None);
        }
        Ok(Some(
            response.text().await.context("Failed to read page body")?,
        ))
    }
}

impl Default for TvTunesScraper {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ThemeScraper for TvTunesScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[TelevisionTunes] Starting search for: {}", show_name);

        let Some(html) = self.get_text(&search_url(show_name)).await? else {
            return Ok(Vec::new());
        };

        // Prefer the show hub (its first track is the main theme); a result
        // page of only individual tracks still yields its top hit directly.
        let hub = html
            .split("href=\"/show/")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .map(|slug| format!("{BASE_URL}/show/{slug}"));
        let html = match hub.as_deref() {
            Some(url) => self.get_text(url).await?.unwrap_or(html),
            None => html,
        };

        match select_audio(&html) {
            Some(url) => {
                tracing::info!("[TelevisionTunes] Selected theme: {url}");
                Ok(vec![ThemeSource::Http { url, referer: None }])
            }
            None => {
                tracing::info!("[TelevisionTunes] No theme file found for: {}", show_name);
                Ok(Vec::new())
            }
        }
    }

    fn source_name(&self) -> &'static str {
        "TelevisionTunes"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_url_uses_new_endpoint() {
        assert_eq!(
            search_url("Banshee"),
            "https://televisiontunes.com/search?q=Banshee"
        );
        assert_eq!(
            search_url("M*A*S*H"),
            "https://televisiontunes.com/search?q=M%2AA%2AS%2AH"
        );
    }

    #[test]
    fn select_audio_takes_first_embedded_mp3() {
        // Trimmed live hub HTML (2026-12): main theme first, variants after.
        let html = r#"<div onclick="playInBar('/uploads/audio/Banshee.mp3','Banshee','Main Theme','/Banshee.html')">x
        <div onclick="playInBar('/uploads/audio/Banshee%20-%20Pilot.mp3','Banshee','Pilot','/Banshee_-_Pilot.html')">"#;
        assert_eq!(
            select_audio(html).as_deref(),
            Some("https://televisiontunes.com/uploads/audio/Banshee.mp3")
        );

        assert_eq!(select_audio("<p>no player</p>"), None);
        assert_eq!(
            select_audio("playInBar('/other/x.mp3')"),
            None,
            "only the audio uploads path is a theme"
        );
    }

    #[test]
    fn hub_link_extraction_is_first_show_only() {
        let html = r#"<a href="/show/Banshee">hub</a><a href="/show/Banshee%20-%20Pilot">t</a>"#;
        let hub = html
            .split("href=\"/show/")
            .nth(1)
            .and_then(|rest| rest.split('"').next());
        assert_eq!(hub, Some("Banshee"));
    }
}
