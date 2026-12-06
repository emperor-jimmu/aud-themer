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

/// Pure: the advancedsearch URL. Titles-only matching: the quoted fulltext
/// query matched podcasts that merely mentioned the show (live probe), while
/// `title:(...)` returns the OST items. The name stays quoted so stray Solr
/// operators in it can't change the query; embedded quotes are dropped.
#[must_use]
pub fn search_url(show_name: &str) -> String {
    let q = format!(
        "title:(\"{}\") AND mediatype:(audio)",
        show_name.replace('"', "")
    );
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
/// first audio file (OST convention puts the opening at track 1). Files
/// announced over the size cap (whole-movie rips) are never candidates.
#[must_use]
pub fn select_audio_file(files: &[MetaFile]) -> Option<&MetaFile> {
    let audio: Vec<&MetaFile> = files
        .iter()
        .filter(|f| {
            let name = f.name.to_lowercase();
            AUDIO_EXTENSIONS.iter().any(|ext| name.ends_with(ext))
        })
        // Unknown sizes stay eligible; the fetcher re-checks while streaming.
        .filter(|f| {
            f.size_bytes()
                .is_none_or(|s| s <= Config::MAX_THEME_FILE_BYTES)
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
    /// Archive.org reports file sizes as decimal byte strings; absent on
    /// some items.
    #[serde(default)]
    pub size: Option<String>,
}

impl MetaFile {
    #[must_use]
    pub fn size_bytes(&self) -> Option<u64> {
        self.size.as_deref().and_then(|s| s.trim().parse().ok())
    }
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

    async fn find_theme_candidates(&self, show_name: &str) -> Result<Vec<(String, String)>> {
        let url = search_url(show_name);
        tracing::info!("[ArchiveOrg] API request: {url}");

        let Some(search) = self.get_json::<SearchResponse>(&url).await? else {
            return Ok(Vec::new());
        };

        let query = show_name.to_lowercase();
        let mut docs: Vec<(f64, &SearchDoc)> = search
            .response
            .docs
            .iter()
            .map(|d| (strsim::jaro_winkler(&d.title().to_lowercase(), &query), d))
            .filter(|(score, _)| *score >= Config::MIN_TITLE_SIMILARITY)
            .collect();
        docs.sort_by(|a, b| b.0.total_cmp(&a.0));
        Ok(docs
            .into_iter()
            .map(|(_, d)| (d.identifier.clone(), d.title()))
            .collect())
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

        // Walk candidates best-title-first; items whose files hold no
        // theme-sized audio (video-only rips, oversized bootlegs) are skipped
        // instead of dooming the whole source.
        for (identifier, title) in self.find_theme_candidates(show_name).await? {
            let metadata_url = format!("{METADATA_BASE}/{}", urlencoding::encode(&identifier));
            let Some(metadata) = self.get_json::<MetadataResponse>(&metadata_url).await? else {
                continue;
            };
            let Some(file) = select_audio_file(&metadata.files) else {
                tracing::info!("[ArchiveOrg] No usable audio in: {identifier} ({title})");
                continue;
            };

            let url = download_url(&identifier, &file.name);
            tracing::info!("[ArchiveOrg] Selected track: {} -> {url}", file.name);
            return Ok(vec![ThemeSource::Http { url, referer: None }]);
        }

        tracing::info!("[ArchiveOrg] No theme file found for: {}", show_name);
        Ok(Vec::new())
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
        assert!(url.contains("title%3A%28%2291%20Days%22%29%20AND%20mediatype%3A%28audio%29"));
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
        let file = |name: &str| MetaFile {
            name: name.to_string(),
            size: None,
        };
        let files = vec![
            file("cover.png"),
            file("12 - Finale.mp3"),
            file("01 - Opening Theme.mp3"),
        ];
        assert_eq!(
            select_audio_file(&files).unwrap().name,
            "01 - Opening Theme.mp3"
        );

        let no_theme = vec![
            file("art.jpg"),
            file("03 - Crollo.mp3"),
            file("01 - Ouverture.flac"),
        ];
        assert_eq!(
            select_audio_file(&no_theme).unwrap().name,
            "03 - Crollo.mp3"
        );

        let images = vec![file("folder.jpg")];
        assert!(select_audio_file(&images).is_none());
    }

    #[test]
    fn skips_files_over_the_size_cap() {
        let sized = |name: &str, size: u64| MetaFile {
            name: name.to_string(),
            size: Some(size.to_string()),
        };

        // The theme-token hit is under the cap; the movie rip never competes.
        let files = vec![
            sized("entire show audio.mp3", 100_000_000),
            sized("01 - Opening Theme.mp3", 2_000_000),
        ];
        assert_eq!(
            select_audio_file(&files).unwrap().name,
            "01 - Opening Theme.mp3"
        );

        // An item that is nothing but huge rips yields no candidate.
        let only_big = vec![sized("full rip.flac", 100_000_000)];
        assert!(select_audio_file(&only_big).is_none());
    }

    #[test]
    fn download_url_percent_encodes_path_segments() {
        assert_eq!(
            download_url("91days-sost", "01 - 91 Days Ouverture.mp3"),
            "https://archive.org/download/91days-sost/01%20-%2091%20Days%20Ouverture.mp3"
        );
    }
}
