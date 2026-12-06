use anyhow::{Context, Result};
use async_trait::async_trait;

use super::{ThemeScraper, ThemeSource};
use crate::browser::SharedBrowser;
use crate::config::Config;
use crate::retry::retry_with_backoff;

const BASE_URL: &str = "https://themes.moe";

pub struct ThemesMoeScraper {
    browser: SharedBrowser,
}

impl ThemesMoeScraper {
    /// Create a new `ThemesMoeScraper` with a shared browser instance
    #[must_use]
    pub fn new(browser: SharedBrowser) -> Self {
        Self { browser }
    }

    async fn search_anime(&self, show_name: &str) -> Result<Option<String>> {
        tracing::info!("[Themes.moe] Starting search for: {}", show_name);

        let browser_arc = self.browser.get().await?;
        let browser_guard = browser_arc.lock().await;
        let browser = browser_guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Browser was closed unexpectedly"))?;

        let page = retry_with_backoff(
            Config::MAX_RETRY_ATTEMPTS,
            Config::RETRY_BACKOFF_FACTOR,
            1000,
            || async {
                browser
                    .new_page("about:blank")
                    .await
                    .context("Failed to create new page")
            },
        )
        .await?;

        // Navigate directly to the search URL - bypasses the broken mode-switcher UI
        let encoded = urlencoding::encode(show_name);
        let search_url = format!("{}/list/search/{}", BASE_URL, encoded);
        tracing::info!("[Themes.moe] Navigating to: {}", search_url);
        page.goto(search_url.as_str())
            .await
            .context("Failed to navigate to Themes.moe search")?
            .wait_for_navigation()
            .await
            .context("Failed to wait for navigation")?;

        // Wait for results to render
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

        // Check for "No anime found" or "No results" using JS
        let no_results: bool = page
            .evaluate_expression(
                r#"
                (function() {
                    const body = document.body.innerText;
                    return body.includes('No anime found') || body.includes('No results available');
                })()
                "#,
            )
            .await
            .ok()
            .and_then(|v| v.value().map(|val| val.as_bool().unwrap_or(false)))
            .unwrap_or(false);

        if no_results {
            tracing::info!("[Themes.moe] No anime found for: {}", show_name);
            return Ok(None);
        }

        // Look for OP theme links in the results table
        let op_links = page
            .find_elements("table a[href*='.webm']")
            .await
            .unwrap_or_default();

        tracing::info!("[Themes.moe] Found {} theme links", op_links.len());

        if op_links.is_empty() {
            tracing::info!("[Themes.moe] No theme links found for: {}", show_name);
            return Ok(None);
        }

        // Find the first OP link (OP1, OP2, etc.)
        for link in &op_links {
            if let Ok(Some(text)) = link.inner_text().await
                && text.to_uppercase().starts_with("OP")
                && let Ok(Some(href)) = link.attribute("href").await
            {
                tracing::info!("[Themes.moe] Found OP theme: {} -> {}", text, href);
                return Ok(Some(href));
            }
        }

        // If no OP found by text, check href for OP pattern
        if let Some(first_link) = op_links.first()
            && let Ok(Some(href)) = first_link.attribute("href").await
            && href.to_uppercase().contains("-OP")
        {
            tracing::info!("[Themes.moe] Found OP theme URL: {}", href);
            return Ok(Some(href));
        }

        tracing::info!("[Themes.moe] No OP themes found for: {}", show_name);
        Ok(None)
    }
}

#[async_trait]
impl ThemeScraper for ThemesMoeScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[Themes.moe] Starting search for: {}", show_name);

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
