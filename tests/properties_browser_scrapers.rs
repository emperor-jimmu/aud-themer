// Selection logic of the browser scrapers, tested through the find_theme
// interface with a scripted BrowserPages adapter (card 4). No Chrome needed.

use anyhow::Result;
use async_trait::async_trait;
use audio_theme_downloader::browser::{BrowserPages, PageLink, PageSnapshot};
use audio_theme_downloader::scrapers::ThemeScraper;
use audio_theme_downloader::scrapers::ThemeSource;
use audio_theme_downloader::scrapers::khinsider::KhinsiderScraper;
use audio_theme_downloader::scrapers::tv_tunes::TvTunesScraper;
use std::sync::{Arc, Mutex};

/// Answers per URL substring; errors if a page was requested unscripted.
#[derive(Default)]
struct UrlMapBrowser {
    pages: Vec<(String, PageSnapshot)>,
    visited: Mutex<Vec<String>>,
}

#[async_trait]
impl BrowserPages for UrlMapBrowser {
    async fn snapshot(&self, url: &str, _selector: &str) -> Result<PageSnapshot> {
        self.visited.lock().unwrap().push(url.to_string());
        self.pages
            .iter()
            .find(|(needle, _)| url.contains(needle))
            .map(|(_, page)| page.clone())
            .ok_or_else(|| anyhow::anyhow!("no scripted page for {url}"))
    }
}

fn link(text: &str, href: &str) -> PageLink {
    PageLink {
        text: text.to_string(),
        href: href.to_string(),
    }
}

fn page(body_text: &str, links: Vec<PageLink>) -> PageSnapshot {
    PageSnapshot {
        body_text: body_text.to_string(),
        links,
    }
}

fn http_url(sources: &[ThemeSource]) -> Option<String> {
    sources.iter().find_map(|s| match s {
        ThemeSource::Http { url, .. } => Some(url.clone()),
        ThemeSource::YouTube { .. } => None,
    })
}

// --- TelevisionTunes two-page flow ---

#[tokio::test]
async fn tv_tunes_follows_search_result_to_download_link() {
    let browser = UrlMapBrowser {
        pages: vec![
            (
                "search.php".into(),
                page(
                    "results",
                    vec![
                        link("Friends", "https://www.televisiontunes.com/Friends.html"),
                        link("Other", "https://www.televisiontunes.com/Other.html"),
                    ],
                ),
            ),
            (
                "Friends.html".into(),
                page(
                    "songs",
                    vec![link(
                        "Download",
                        "https://www.televisiontunes.com/song/download/56168",
                    )],
                ),
            ),
        ],
        visited: Mutex::new(Vec::new()),
    };
    let scraper = TvTunesScraper::new(Arc::new(browser));

    let sources = scraper.find_theme("Friends").await.unwrap();

    assert_eq!(
        http_url(&sources).as_deref(),
        Some("https://www.televisiontunes.com/song/download/56168")
    );
    assert!(matches!(
        &sources[0],
        ThemeSource::Http { referer: None, .. }
    ));
}

#[tokio::test]
async fn tv_tunes_no_results_never_opens_a_second_page() {
    let browser = Arc::new(UrlMapBrowser {
        pages: vec![("search.php".into(), page("no results", Vec::new()))],
        visited: Mutex::new(Vec::new()),
    });
    let scraper = TvTunesScraper::new(browser.clone());

    assert!(scraper.find_theme("NoSuchShow").await.unwrap().is_empty());
    assert_eq!(browser.visited.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn tv_tunes_result_page_without_download_link_is_not_found() {
    let browser = UrlMapBrowser {
        pages: vec![
            (
                "search.php".into(),
                page(
                    "r",
                    vec![link("X", "https://www.televisiontunes.com/X.html")],
                ),
            ),
            ("X.html".into(), page("songs", Vec::new())),
        ],
        visited: Mutex::new(Vec::new()),
    };
    let scraper = TvTunesScraper::new(Arc::new(browser));

    assert!(scraper.find_theme("X").await.unwrap().is_empty());
}

// --- Khinsider three-page flow ---

#[tokio::test]
async fn khinsider_follows_search_to_theme_track_to_cdn_link() {
    let browser = Arc::new(UrlMapBrowser {
        pages: vec![
            (
                ".mp3".into(),
                page(
                    "track",
                    vec![
                        link(
                            "this",
                            "https://downloads.khinsider.com/game-soundtracks/album/naruto-ost/02.mp3?theme=dark",
                        ),
                        link(
                            "mp3",
                            "https://jetta.vgmtreasurechest.com/soundtracks/naruto-ost/tok/02.mp3",
                        ),
                        link(
                            "flac",
                            "https://jetta.vgmtreasurechest.com/soundtracks/naruto-ost/tok/02.flac",
                        ),
                    ],
                ),
            ),
            (
                "/album/".into(),
                page(
                    "album",
                    vec![
                        link(
                            "01. Fugue",
                            "https://downloads.khinsider.com/game-soundtracks/album/naruto-ost/01.mp3",
                        ),
                        link(
                            "02. Opening Theme",
                            "https://downloads.khinsider.com/game-soundtracks/album/naruto-ost/02.mp3",
                        ),
                    ],
                ),
            ),
            (
                "/search".into(),
                page(
                    "results",
                    vec![link(
                        "",
                        "https://downloads.khinsider.com/game-soundtracks/album/naruto-ost",
                    )],
                ),
            ),
        ],
        visited: Mutex::new(Vec::new()),
    });
    let scraper = KhinsiderScraper::new(browser.clone());

    let sources = scraper.find_theme("Naruto").await.unwrap();
    assert_eq!(
        http_url(&sources).as_deref(),
        Some("https://jetta.vgmtreasurechest.com/soundtracks/naruto-ost/tok/02.mp3")
    );

    // Needle order: track URLs contain both ".mp3" and "/album/".
    let visited = browser.visited.lock().unwrap();
    assert_eq!(visited.len(), 3);
    // The theme-named track won over track 01.
    assert!(visited[2].ends_with("/02.mp3"), "visited: {visited:?}");
}

#[tokio::test]
async fn khinsider_no_results_never_opens_an_album_page() {
    let browser = Arc::new(UrlMapBrowser {
        pages: vec![("/search".into(), page("empty", Vec::new()))],
        visited: Mutex::new(Vec::new()),
    });
    let scraper = KhinsiderScraper::new(browser.clone());

    assert!(scraper.find_theme("NoSuchShow").await.unwrap().is_empty());
    assert_eq!(browser.visited.lock().unwrap().len(), 1);
}
