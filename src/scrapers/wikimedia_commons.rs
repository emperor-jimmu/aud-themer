use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;

use super::{ThemeScraper, ThemeSource};
use crate::config::Config;
use crate::fetcher::api_client;
use crate::retry::retry_with_backoff;

const API_URL: &str = "https://commons.wikimedia.org/w/api.php";
const AUDIO_EXTENSIONS: [&str; 4] = ["mp3", "flac", "ogg", "wav"];

/// Pure: one-call MediaWiki generator search in the File: namespace.
/// The `<name> theme` phrase is part of the query: bare names fetch photos.
#[must_use]
pub fn search_url(show_name: &str) -> String {
    format!(
        "{API_URL}?action=query&format=json&generator=search&gsrsearch={}&gsrnamespace=6&gsrlimit=8&prop=imageinfo&iiprop=url%7Cmime%7Csize",
        urlencoding::encode(&format!("{show_name} theme"))
    )
}

#[derive(Debug, Deserialize)]
pub(crate) struct ApiResponse {
    query: Option<Query>,
}

#[derive(Debug, Deserialize)]
struct Query {
    #[serde(default)]
    pages: HashMap<String, Page>,
}

#[derive(Debug, Deserialize)]
struct Page {
    title: String,
    /// Search relevance position from the generator (1 = best).
    #[serde(default)]
    index: u32,
    #[serde(rename = "imageinfo", default)]
    infos: Vec<FileInfo>,
}

#[derive(Debug, Deserialize)]
struct FileInfo {
    url: String,
    #[serde(default)]
    size: u64,
}

/// First relevance-ordered hit that is a known audio extension, within
/// the size cap, and whose filename resembles the show. Commons fulltext
/// happily returns flickr photos ("Cheers to endless golden skies") for
/// title queries, so the similarity floor does the filtering here.
#[must_use]
pub(crate) fn select_theme_audio(response: ApiResponse, show_name: &str) -> Option<String> {
    let query = response.query?;
    let mut pages: Vec<&Page> = query.pages.values().collect();
    pages.sort_by_key(|page| page.index);

    let query = show_name.to_lowercase();
    for page in pages {
        let name = page
            .title
            .strip_prefix("File:")
            .unwrap_or(&page.title)
            .to_lowercase();
        let Some((stem, ext)) = name.rsplit_once('.') else {
            continue;
        };
        if !AUDIO_EXTENSIONS.contains(&ext)
            || strsim::jaro_winkler(stem, &query) < Config::MIN_TITLE_SIMILARITY
        {
            continue;
        }
        for info in &page.infos {
            // Same window the fetcher enforces; never offer a doomed source.
            if info.size >= Config::MIN_FILE_SIZE_BYTES && info.size <= Config::MAX_THEME_FILE_BYTES
            {
                return Some(info.url.clone());
            }
        }
    }
    None
}

pub struct WikimediaCommonsScraper {
    client: Client,
}

impl WikimediaCommonsScraper {
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: api_client(),
        }
    }
}

impl Default for WikimediaCommonsScraper {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ThemeScraper for WikimediaCommonsScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[WikimediaCommons] Starting search for: {}", show_name);

        let response = retry_with_backoff(
            Config::MAX_RETRY_ATTEMPTS,
            Config::RETRY_BACKOFF_FACTOR,
            1000,
            || async {
                self.client
                    .get(search_url(show_name))
                    .send()
                    .await
                    .context("Failed to request Wikimedia Commons API")
            },
        )
        .await?;

        let status = response.status();
        if !status.is_success() {
            tracing::warn!("[WikimediaCommons] API returned status {status}");
            return Ok(Vec::new());
        }

        let payload: ApiResponse = response
            .json()
            .await
            .context("Failed to parse Wikimedia Commons response")?;

        match select_theme_audio(payload, show_name) {
            Some(url) => {
                tracing::info!("[WikimediaCommons] Selected file: {url}");
                Ok(vec![ThemeSource::Http {
                    url,
                    referer: Some("https://commons.wikimedia.org/"),
                }])
            }
            None => {
                tracing::info!("[WikimediaCommons] No theme file found for: {}", show_name);
                Ok(Vec::new())
            }
        }
    }

    fn source_name(&self) -> &'static str {
        "WikimediaCommons"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(payload: &str) -> ApiResponse {
        serde_json::from_str(payload).unwrap()
    }

    #[test]
    fn search_url_pins_generator_query_shape() {
        let url = search_url("Doctor Who");
        assert!(url.starts_with("https://commons.wikimedia.org/w/api.php?action=query"));
        assert!(url.contains("generator=search"));
        assert!(url.contains("gsrsearch=Doctor%20Who%20theme"));
        assert!(url.contains("gsrnamespace=6"));
    }

    #[test]
    fn picks_audio_skips_photo_noise_and_below_min() {
        let payload = r#"{"query":{"pages":{
            "1":{"index":1,"title":"File:Some Show theme.mp3","imageinfo":[{"url":"https://upload.wikimedia.org/full.mp3","size":4692049,"mime":"audio/mpeg"}]},
            "2":{"index":2,"title":"File:Some Show poster.jpg","imageinfo":[{"url":"https://upload.wikimedia.org/p.jpg","size":1616988,"mime":"image/jpeg"}]}
        }}}"#;
        assert_eq!(
            select_theme_audio(parse(payload), "Some Show").as_deref(),
            Some("https://upload.wikimedia.org/full.mp3")
        );

        // Trimmed live API capture (2026-12). The real Doctor Who theme file
        // is a 30-second, 292 KB ogg - under the global minimum-size floor,
        // so it is (correctly) not offered as a source.
        let dw = r#"{"query":{"pages":{
            "1":{"index":1,"title":"File:Doctor Who theme.ogg","imageinfo":[{"url":"https://upload.wikimedia.org/a/doctor-who.ogg","size":292049,"mime":"application/ogg"}]},
            "2":{"index":2,"title":"File:Dr. Who Tardis pedal-bin.jpg","imageinfo":[{"url":"https://upload.wikimedia.org/b.jpg","size":1616988,"mime":"image/jpeg"}]},
            "5":{"index":5,"title":"File:Doctor Grimshawe's Secret.djvu","imageinfo":[{"url":"https://upload.wikimedia.org/c.djvu","size":11395581,"mime":"image/vnd.djvu"}]}
        }}}"#;
        assert_eq!(select_theme_audio(parse(dw), "Doctor Who"), None);
    }

    #[test]
    fn rejects_word_sense_noise() {
        // Live "Cheers theme" capture: every hit is a photo or unrelated.
        let payload = r#"{"query":{"pages":{
            "1":{"index":1,"title":"File:Where everybody knows your name! (8882528189).jpg","imageinfo":[{"url":"https://upload.wikimedia.org/x.jpg","size":50000}]},
            "2":{"index":2,"title":"File:Cheers to endless golden skies.jpg","imageinfo":[{"url":"https://upload.wikimedia.org/y.jpg","size":50000}]}
        }}}"#;
        assert_eq!(select_theme_audio(parse(payload), "Cheers"), None);
    }

    #[test]
    fn respects_size_and_min_guards() {
        let payload = r#"{"query":{"pages":{
            "1":{"index":1,"title":"File:Some Show theme.mp3","imageinfo":[{"url":"https://upload.wikimedia.org/big.mp3","size":100000000}]}
        }}}"#;
        assert_eq!(select_theme_audio(parse(payload), "Some Show"), None);

        // A zero-size entry must not win either (fetcher min-size still applies).
        let payload = r#"{"query":{"pages":{
            "1":{"index":1,"title":"File:Some Show theme.flac","imageinfo":[{"url":"https://upload.wikimedia.org/z.flac","size":0},{"url":"https://upload.wikimedia.org/ok.flac","size":3000000}]}
        }}}"#;
        assert_eq!(
            select_theme_audio(parse(payload), "Some Show").as_deref(),
            Some("https://upload.wikimedia.org/ok.flac")
        );
    }
}
