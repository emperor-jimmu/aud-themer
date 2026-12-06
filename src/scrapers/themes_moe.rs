use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

use super::{ThemeScraper, ThemeSource};
use crate::browser::BrowserPages;

const BASE_URL: &str = "https://themes.moe";

pub struct ThemesMoeScraper {
    browser: Arc<dyn BrowserPages>,
}

impl ThemesMoeScraper {
    /// Create a new `ThemesMoeScraper` with the browser seam
    #[must_use]
    pub fn new(browser: Arc<dyn BrowserPages>) -> Self {
        Self { browser }
    }

    async fn search_anime(&self, show_name: &str) -> Result<Option<String>> {
        tracing::info!("[Themes.moe] Starting search for: {}", show_name);

        // Navigate directly to the search URL - bypasses the broken mode-switcher UI
        let encoded = urlencoding::encode(show_name);
        let search_url = format!("{}/list/search/{}", BASE_URL, encoded);
        tracing::info!("[Themes.moe] Navigating to: {}", search_url);

        let snapshot = self
            .browser
            .snapshot(&search_url, "table a[href*='.webm']")
            .await?;

        if snapshot.body_text.contains("No anime found")
            || snapshot.body_text.contains("No results available")
        {
            tracing::info!("[Themes.moe] No anime found for: {}", show_name);
            return Ok(None);
        }

        tracing::info!("[Themes.moe] Found {} theme links", snapshot.links.len());
        if snapshot.links.is_empty() {
            tracing::info!("[Themes.moe] No theme links found for: {}", show_name);
            return Ok(None);
        }

        // Find the first OP link (OP1, OP2, etc.) by text
        for link in &snapshot.links {
            if link.text.to_uppercase().starts_with("OP") {
                tracing::info!(
                    "[Themes.moe] Found OP theme: {} -> {}",
                    link.text,
                    link.href
                );
                return Ok(Some(link.href.clone()));
            }
        }

        // If no OP found by text, check the first link's href for an OP pattern
        if let Some(first_link) = snapshot.links.first()
            && first_link.href.to_uppercase().contains("-OP")
        {
            tracing::info!("[Themes.moe] Found OP theme URL: {}", first_link.href);
            return Ok(Some(first_link.href.clone()));
        }

        tracing::info!("[Themes.moe] No OP themes found for: {}", show_name);
        Ok(None)
    }
}

#[async_trait]
impl ThemeScraper for ThemesMoeScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        let Some(media_url) = self.search_anime(show_name).await? else {
            tracing::info!("[Themes.moe] No theme found for: {}", show_name);
            return Ok(Vec::new());
        };

        Ok(vec![ThemeSource::Http {
            url: media_url,
            referer: Some("https://animethemes.moe/"),
        }])
    }

    fn source_name(&self) -> &'static str {
        "Themes.moe"
    }
}
