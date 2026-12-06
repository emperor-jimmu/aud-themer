use anyhow::{Context, Result};
use async_trait::async_trait;

use super::{ThemeScraper, ThemeSource};
use crate::browser::SharedBrowser;
use crate::config::Config;
use crate::retry::retry_with_backoff;

const BASE_URL: &str = "https://www.televisiontunes.com";

pub struct TvTunesScraper {
    browser: SharedBrowser,
}

impl TvTunesScraper {
    /// Create a new `TvTunesScraper` with a shared browser instance
    #[must_use]
    pub fn new(browser: SharedBrowser) -> Self {
        Self { browser }
    }

    async fn search_show(&self, show_name: &str) -> Result<Option<String>> {
        tracing::info!("[TelevisionTunes] Starting search for: {}", show_name);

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

        // Navigate directly to search results page
        let search_url = format!(
            "{}/search.php?q={}",
            BASE_URL,
            urlencoding::encode(show_name)
        );

        tracing::info!("[TelevisionTunes] Navigating to search URL: {}", search_url);

        page.goto(&search_url)
            .await
            .context("Failed to navigate to search results")?
            .wait_for_navigation()
            .await
            .context("Failed to wait for navigation")?;

        // Wait for search results to load
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

        // Find search result links - look for links in the search results area
        let results = page
            .find_elements("a[href*='.html']")
            .await
            .unwrap_or_default();

        tracing::info!("[TelevisionTunes] Found {} search results", results.len());

        if results.is_empty() {
            tracing::info!("[TelevisionTunes] No results found for: {}", show_name);
            return Ok(None);
        }

        // Get the first result's href
        let first_result = &results[0];
        let href = first_result
            .attribute("href")
            .await
            .context("Failed to get href attribute")?;

        if let Some(href) = href {
            let full_url = if href.starts_with("http") {
                href
            } else {
                format!("{}/{}", BASE_URL, href.trim_start_matches('/'))
            };
            tracing::info!("[TelevisionTunes] Selected result page: {}", full_url);
            Ok(Some(full_url))
        } else {
            tracing::warn!("[TelevisionTunes] First result has no href attribute");
            Ok(None)
        }
    }

    async fn find_download_url(&self, url: &str) -> Result<Option<String>> {
        tracing::info!("[TelevisionTunes] Opening result page: {}", url);

        let browser_arc = self.browser.get().await?;
        let browser_guard = browser_arc.lock().await;
        let browser = browser_guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Browser was closed unexpectedly"))?;
        let page = browser
            .new_page(url)
            .await
            .context("Failed to create page for download link")?;

        page.wait_for_navigation()
            .await
            .context("Failed to wait for page load")?;

        // Wait for page to fully load
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

        // Find download link - it's in the format /song/download/{id}
        let Ok(link) = page.find_element("a[href*='/song/download/']").await else {
            tracing::warn!("[TelevisionTunes] No download link found on page: {}", url);
            return Ok(None);
        };

        let href = link
            .attribute("href")
            .await
            .context("Failed to get download link")?;

        let Some(download_url) = href else {
            tracing::warn!("[TelevisionTunes] Download link has no href attribute");
            return Ok(None);
        };

        let full_url = if download_url.starts_with("http") {
            download_url
        } else {
            format!("{BASE_URL}{download_url}")
        };

        tracing::info!("[TelevisionTunes] Found download URL: {}", full_url);
        Ok(Some(full_url))
    }
}

#[async_trait]
impl ThemeScraper for TvTunesScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[TelevisionTunes] Starting search for: {}", show_name);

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
