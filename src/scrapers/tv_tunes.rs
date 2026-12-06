use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

use super::{ThemeScraper, ThemeSource};
use crate::browser::BrowserPages;

const BASE_URL: &str = "https://www.televisiontunes.com";

pub struct TvTunesScraper {
    browser: Arc<dyn BrowserPages>,
}

impl TvTunesScraper {
    /// Create a new `TvTunesScraper` with the browser seam
    #[must_use]
    pub fn new(browser: Arc<dyn BrowserPages>) -> Self {
        Self { browser }
    }

    async fn search_show(&self, show_name: &str) -> Result<Option<String>> {
        tracing::info!("[TelevisionTunes] Starting search for: {}", show_name);

        // Navigate directly to search results page
        let search_url = format!(
            "{}/search.php?q={}",
            BASE_URL,
            urlencoding::encode(show_name)
        );
        tracing::info!("[TelevisionTunes] Navigating to search URL: {}", search_url);

        let snapshot = self
            .browser
            .snapshot(&search_url, "a[href*='.html']")
            .await?;

        tracing::info!(
            "[TelevisionTunes] Found {} search results",
            snapshot.links.len()
        );

        let Some(first_result) = snapshot.links.first() else {
            tracing::info!("[TelevisionTunes] No results found for: {}", show_name);
            return Ok(None);
        };

        tracing::info!(
            "[TelevisionTunes] Selected result page: {}",
            first_result.href
        );
        Ok(Some(first_result.href.clone()))
    }

    async fn find_download_url(&self, url: &str) -> Result<Option<String>> {
        tracing::info!("[TelevisionTunes] Opening result page: {}", url);

        let snapshot = self
            .browser
            .snapshot(url, "a[href*='/song/download/']")
            .await?;

        let Some(link) = snapshot.links.first() else {
            tracing::warn!("[TelevisionTunes] No download link found on page: {}", url);
            return Ok(None);
        };

        tracing::info!("[TelevisionTunes] Found download URL: {}", link.href);
        Ok(Some(link.href.clone()))
    }
}

#[async_trait]
impl ThemeScraper for TvTunesScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        // Search for the show
        let Some(result_url) = self.search_show(show_name).await? else {
            tracing::info!("[TelevisionTunes] No show found for: {}", show_name);
            return Ok(Vec::new());
        };

        // Extract the download URL from the result page
        let Some(download_url) = self.find_download_url(&result_url).await? else {
            tracing::info!("[TelevisionTunes] No download link for: {}", show_name);
            return Ok(Vec::new());
        };

        Ok(vec![ThemeSource::Http {
            url: download_url,
            referer: None,
        }])
    }

    fn source_name(&self) -> &'static str {
        "TelevisionTunes"
    }
}
