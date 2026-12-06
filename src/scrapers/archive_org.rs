use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;

use super::{ThemeScraper, ThemeSource};
use crate::config::Config;
use crate::fetcher::api_client;
use crate::retry::retry_with_backoff;

const SEARCH_BASE: &str = "https://archive.org/advancedsearch.php";
const METADATA_BASE: &str = "https://archive.org/metadata";
const DOWNLOAD_BASE: &str = "https://archive.org/download";

/// Tokens that mark a track as the actual theme in an OST file listing.
/// Anime soundtrack albums put the opening first far more often than not,
/// so `select_audio_file` falls back to the first audio file.
const THEME_TOKENS: [&str; 5] = ["opening", "op", "ed", "ending", "theme"];
const AUDIO_EXTENSIONS: [&str; 3] = ["mp3", "flac", "ogg"];

/// Pure: the advancedsearch URL. The name is quoted so stray Solr operators
/// in it can't change the query; embedded quotes are dropped.
#[must_use]
pub fn search_url(show_name: &str) -> String {
    let q = format!("\"{}\" AND mediatype:(audio)", show_name.replace('"', ""));
    let params = [
        ("q", q),
        ("fl[]", "identifier".to_string()),
        ("fl[]", "title".to_string()),
        ("rows", "5".to_string()),
        ("output", "json".to_string()),
    ];
    let query_string = params
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{SEARCH_BASE}?{query_string}")
}

#[must_use]
pub fn download_url(identifier: &str, filename: &str) -> String {
    format!(
        "{}/{}/{}",
        DOWNLOAD_BASE,
        urlencoding::encode(identifier),
        urlencoding::encode(filename)
    )
}

/// Pick the theme track: one whose filename contains a theme token, else the
/// first audio file (OST convention puts the opening at track 1).
#[must_use]
pub fn select_audio_file(files: &[MetaFile]) -> Option<&MetaFile> {
    let audio: Vec<&MetaFile> = files
        .iter()
        .filter(|f| {
            let name = f.name.to_lowercase();
            AUDIO_EXTENSIONS.iter().any(|ext| name.ends_with(ext))
        })
        .collect();

    audio
        .iter()
        .copied()
        .find(|f| {
            f.name
                .to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .any(|token| THEME_TOKENS.contains(&token))
        })
        .or_else(|| audio.first().copied())
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    response: SearchDocs,
}

#[derive(Debug, Deserialize)]
struct SearchDocs {
    #[serde(default)]
    docs: Vec<SearchDoc>,
}

#[derive(Debug, Deserialize)]
struct SearchDoc {
    identifier: String,
    // Archive titles are usually strings but sometimes arrays.
    #[serde(default)]
    title: Option<serde_json::Value>,
}

impl SearchDoc {
    fn title(&self) -> String {
        match &self.title {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Array(items)) => items
                .first()
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            _ => String::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct MetadataResponse {
    #[serde(default)]
    files: Vec<MetaFile>,
}

#[derive(Debug, Deserialize)]
pub struct MetaFile {
    pub name: String,
}

pub struct ArchiveOrgScraper {
    client: Client,
}

impl ArchiveOrgScraper {
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: api_client(),
        }
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<Option<T>> {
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
            tracing::warn!("[ArchiveOrg] API returned non-success status: {}", status);
            return Ok(None);
        }

        let payload = response
            .json::<T>()
            .await
            .context("Failed to parse Archive.org API response")?;
        Ok(Some(payload))
    }

    async fn find_item(&self, show_name: &str) -> Result<Option<String>> {
        let url = search_url(show_name);
        tracing::info!("[ArchiveOrg] API request: {url}");

        let Some(search) = self.get_json::<SearchResponse>(&url).await? else {
            return Ok(None);
        };

        let Some(best) = search.response.docs.iter().max_by(|a, b| {
            let score_a =
                strsim::jaro_winkler(&a.title().to_lowercase(), &show_name.to_lowercase());
            let score_b =
                strsim::jaro_winkler(&b.title().to_lowercase(), &show_name.to_lowercase());
            score_a
                .partial_cmp(&score_b)
                .unwrap_or(std::cmp::Ordering::Equal)
        }) else {
            tracing::info!("[ArchiveOrg] No items found for: {}", show_name);
            return Ok(None);
        };

        tracing::info!(
            "[ArchiveOrg] Best item: {} ({})",
            best.title(),
            best.identifier
        );
        Ok(Some(best.identifier.clone()))
    }
}

impl Default for ArchiveOrgScraper {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ThemeScraper for ArchiveOrgScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[ArchiveOrg] Starting search for: {}", show_name);

        // Search audio items for the show
        let Some(identifier) = self.find_item(show_name).await? else {
            return Ok(Vec::new());
        };

        // List the item's files
        let metadata_url = format!("{METADATA_BASE}/{identifier}");
        let Some(metadata) = self.get_json::<MetadataResponse>(&metadata_url).await? else {
            return Ok(Vec::new());
        };

        // Pick the theme track
        let Some(file) = select_audio_file(&metadata.files) else {
            tracing::warn!("[ArchiveOrg] No audio files in item: {identifier}");
            return Ok(Vec::new());
        };

        let url = download_url(&identifier, &file.name);
        tracing::info!("[ArchiveOrg] Selected track: {} -> {url}", file.name);

        Ok(vec![ThemeSource::Http { url, referer: None }])
    }

    fn source_name(&self) -> &'static str {
        "ArchiveOrg"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_url_quotes_name_and_pins_params() {
        let url = search_url("91 Days");
        assert!(url.starts_with("https://archive.org/advancedsearch.php?"));
        assert!(url.contains("q=%2291%20Days%22%20AND%20mediatype%3A%28audio%29"));
        assert!(url.contains("output=json"));

        // Solr syntax in the name cannot escape the quoted phrase.
        assert!(search_url("Show OR title:x").contains("%22Show%20OR%20title%3Ax%22"));
    }

    #[test]
    fn parses_real_search_payload() {
        // Trimmed capture of a live advancedsearch response (2026-12).
        let payload = r#"{"response":{"numFound":18,"docs":[
            {"identifier":"91days-original-soundtrack-sost-1019","title":"91Days Original Soundtrack (SOST-1019)"},
            {"identifier":"random-talk","title":["A conversation","other"]}
        ]}}"#;
        let search: SearchResponse = serde_json::from_str(payload).unwrap();
        assert_eq!(search.response.docs.len(), 2);
        // Array titles degrade to their first entry instead of failing.
        assert_eq!(search.response.docs[1].title(), "A conversation");
    }

    #[test]
    fn prefers_theme_token_then_first_audio_file() {
        let files: Vec<MetaFile> = ["cover.png", "12 - Finale.mp3", "01 - Opening Theme.mp3"]
            .iter()
            .map(|name| MetaFile {
                name: (*name).to_string(),
            })
            .collect();
        assert_eq!(
            select_audio_file(&files).unwrap().name,
            "01 - Opening Theme.mp3"
        );

        let no_theme: Vec<MetaFile> = ["art.jpg", "03 - Crollo.mp3", "01 - Ouverture.flac"]
            .iter()
            .map(|name| MetaFile {
                name: (*name).to_string(),
            })
            .collect();
        assert_eq!(
            select_audio_file(&no_theme).unwrap().name,
            "03 - Crollo.mp3"
        );

        let images: Vec<MetaFile> = vec![MetaFile {
            name: "folder.jpg".to_string(),
        }];
        assert!(select_audio_file(&images).is_none());
    }

    #[test]
    fn download_url_percent_encodes_path_segments() {
        assert_eq!(
            download_url("91days-sost", "01 - 91 Days Ouverture.mp3"),
            "https://archive.org/download/91days-sost/01%20-%2091%20Days%20Ouverture.mp3"
        );
    }
}
