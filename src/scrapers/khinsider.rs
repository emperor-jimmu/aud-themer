use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

use super::{ThemeScraper, ThemeSource};
use crate::browser::{BrowserPages, PageLink};

const BASE_URL: &str = "https://downloads.khinsider.com";
/// The site's HTML is bot-protected (403 for plain HTTP clients), so every
/// page goes through the browser seam; only the CDN file itself is fetched
/// directly, where a plain request succeeds.
const CDN_HOST: &str = "vgmtreasurechest.com";

/// Tokens that mark a track as the actual theme; first track is the
/// fallback, matching the OST convention (see the Archive.org scraper).
const THEME_TOKENS: [&str; 5] = ["opening", "op", "ed", "ending", "theme"];

#[must_use]
pub fn search_url(show_name: &str) -> String {
    format!(
        "{BASE_URL}/search?search={}",
        urlencoding::encode(show_name)
    )
}

/// Strip the query from an href ("...mp3?theme=dark" -> "...mp3").
fn path_of(href: &str) -> &str {
    href.split('?').next().unwrap_or(href)
}

fn has_theme_token(text: &str) -> bool {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| THEME_TOKENS.contains(&token))
}

/// Pick a track page from an album's track list: theme-named track first,
/// else the first track.
#[must_use]
pub fn select_track_link(links: &[PageLink]) -> Option<&PageLink> {
    let tracks: Vec<&PageLink> = links
        .iter()
        .filter(|l| path_of(&l.href).to_lowercase().ends_with(".mp3"))
        .collect();
    tracks
        .iter()
        .copied()
        .find(|l| has_theme_token(&l.text))
        .or_else(|| tracks.first().copied())
}

/// From a track page's links, keep only the CDN file anchor — the page also
/// anchors to itself with an href ending in .mp3, and offers a .flac twin.
#[must_use]
pub fn select_cdn_mp3(links: &[PageLink]) -> Option<String> {
    links
        .iter()
        .map(|l| l.href.clone())
        .find(|href| href.contains(CDN_HOST) && path_of(href).to_lowercase().ends_with(".mp3"))
}

pub struct KhinsiderScraper {
    browser: Arc<dyn BrowserPages>,
}

impl KhinsiderScraper {
    /// Create a new `KhinsiderScraper` with the browser seam
    #[must_use]
    pub fn new(browser: Arc<dyn BrowserPages>) -> Self {
        Self { browser }
    }
}

#[async_trait]
impl ThemeScraper for KhinsiderScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[Khinsider] Starting search for: {}", show_name);

        // 1. Search page -> album links
        let snapshot = self
            .browser
            .snapshot(
                &search_url(show_name),
                "a[href*='/game-soundtracks/album/']",
            )
            .await?;
        let Some(album) = snapshot
            .links
            .iter()
            .find(|l| l.href.contains("/game-soundtracks/album/"))
        else {
            tracing::info!("[Khinsider] No albums found for: {}", show_name);
            return Ok(Vec::new());
        };
        tracing::info!("[Khinsider] Selected album: {}", album.href);

        // 2. Album page -> track list
        let snapshot = self
            .browser
            .snapshot(&album.href, "a[href*='.mp3']")
            .await?;
        let Some(track) = select_track_link(&snapshot.links) else {
            tracing::info!("[Khinsider] No tracks on album page: {}", album.href);
            return Ok(Vec::new());
        };
        tracing::info!("[Khinsider] Selected track page: {}", track.href);

        // 3. Track page -> CDN mp3 anchor
        let snapshot = self
            .browser
            .snapshot(&track.href, "a[href*='.mp3']")
            .await?;
        let Some(cdn_url) = select_cdn_mp3(&snapshot.links) else {
            tracing::info!(
                "[Khinsider] No CDN download link on track page: {}",
                track.href
            );
            return Ok(Vec::new());
        };
        tracing::info!("[Khinsider] Found download URL: {cdn_url}");

        Ok(vec![ThemeSource::Http {
            url: cdn_url,
            referer: None,
        }])
    }

    fn source_name(&self) -> &'static str {
        "Khinsider"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(text: &str, href: &str) -> PageLink {
        PageLink {
            text: text.to_string(),
            href: href.to_string(),
        }
    }

    #[test]
    fn search_url_uses_form_parameter() {
        assert_eq!(
            search_url("91 Days"),
            "https://downloads.khinsider.com/search?search=91%20Days"
        );
    }

    #[test]
    fn track_selection_prefers_theme_token_then_first() {
        let links = vec![
            link("01. Title Screen", "https://x/album/a/01.mp3"),
            link("02. Opening ~", "https://x/album/a/02.mp3"),
            link("03. Battle", "https://x/album/a/03.mp3"),
        ];
        assert_eq!(select_track_link(&links).unwrap().text, "02. Opening ~");

        let no_theme = vec![
            link("01. Fugue", "https://x/album/a/01.mp3"),
            link("02. Cello", "https://x/album/a/02.mp3"),
        ];
        assert_eq!(select_track_link(&no_theme).unwrap().text, "01. Fugue");

        let no_tracks = vec![link("Home", "https://x/")];
        assert!(select_track_link(&no_tracks).is_none());
    }

    #[test]
    fn cdn_pick_skips_self_links_and_flac() {
        let links = vec![
            link(
                "play",
                "https://downloads.khinsider.com/game-soundtracks/album/a/01.mp3?theme=dark",
            ),
            link(
                "mp3",
                "https://jetta.vgmtreasurechest.com/soundtracks/a/tok/01.mp3",
            ),
            link(
                "flac",
                "https://jetta.vgmtreasurechest.com/soundtracks/a/tok/01.flac",
            ),
        ];
        assert_eq!(
            select_cdn_mp3(&links).as_deref(),
            Some("https://jetta.vgmtreasurechest.com/soundtracks/a/tok/01.mp3")
        );

        let only_flac = vec![link("flac", "https://jetta.vgmtreasurechest.com/a/01.flac")];
        assert!(select_cdn_mp3(&only_flac).is_none());
    }
}
