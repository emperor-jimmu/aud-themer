use async_trait::async_trait;

pub mod anime_themes;
pub mod archive_org;
pub mod tv_tunes;
pub mod wikimedia_commons;
pub mod youtube;

/// A description of where one copy of a theme can be acquired,
/// as reported by a scraper. Scrapers never acquire (ADR-0001).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeSource {
    /// Direct media URL; `referer` is sent as a hotlink-guard header pair.
    Http {
        url: String,
        referer: Option<&'static str>,
    },
    /// YouTube video ID, acquired via yt-dlp.
    YouTube { video_id: String },
}

/// Trait for theme scrapers: they only find.
#[async_trait]
pub trait ThemeScraper: Send + Sync {
    /// Search for theme sources for a show, in priority order.
    ///
    /// # Arguments
    /// * `show_name` - The sanitized search name (year stripped, search-unsafe
    ///   characters removed) — already prepared by the orchestrator
    ///
    /// # Returns
    /// * `Ok(sources)` - Non-empty = something was found; empty = not found here
    /// * `Err` - The search itself failed
    ///
    /// Either outcome just moves the waterfall to the next source.
    async fn find_theme(&self, show_name: &str) -> anyhow::Result<Vec<ThemeSource>>;

    /// Same, with the folder's release year (from a trailing "(2025)") for
    /// sources where bare show names are ambiguous. Default ignores it.
    async fn find_theme_with_year(
        &self,
        show_name: &str,
        _year: Option<&str>,
    ) -> anyhow::Result<Vec<ThemeSource>> {
        self.find_theme(show_name).await
    }

    /// Returns the human-readable name of this scraper source
    fn source_name(&self) -> &'static str;
}
