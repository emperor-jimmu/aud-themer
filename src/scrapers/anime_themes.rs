use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{ThemeScraper, ThemeSource};
use crate::config::Config;
use crate::fetcher::api_client;
use crate::retry::retry_with_backoff;

// The JSON:API host (api.animethemes.moe) is deprecated, slated for removal,
// and sits behind a Cloudflare bot challenge that answers non-browser clients
// with 503. The supported interface is this GraphQL endpoint, which needs
// Content-Type + User-Agent headers (supplied by `api_client`).
const GRAPHQL_URL: &str = "https://rs.animethemes.moe/graphql";

// `titleLike` matches only the exact indexed (romaji) title, so localized or
// misspaced folder names miss. Resolution then falls back, in order of trust:
// AnimeThemes' own search box first (matches titles + synonyms, hits in
// relevance order - it resolves "FateZero" -> "Fate/Zero")...
const NATIVE_SEARCH_QUERY: &str = "query($q: String!) { search(search: $q, first: 5, page: 1) { anime { data { title { romaji english } themes { slug type entries { videos { nodes { link audio { link } } } } } } } } }";

// ...then AniList, which bridges titles AnimeThemes has no text match for:
// it searches every title field, and AnimeThemes links rows to AniList ids.
const ANILIST_URL: &str = "https://graphql.anilist.co";
const ANILIST_QUERY: &str = "query($search: String!){ Page(perPage: 3){ media(search: $search, type: ANIME){ id title{ romaji english } } } }";

/// AnimeThemes links every anime to external-site ids (AniList, MAL, ...).
/// Bridging by id finds the exact row even when the two sites spell the same
/// title differently ("Hagure Yuusha no Estetica" vs "... no Aesthetica").
const EXT_SITE_QUERY: &str = "query($ids: [Int!]!) { filterAnimeByExternalSite(site: ANILIST, id: $ids) { title { romaji english } themes { slug type entries { videos { nodes { link audio { link } } } } } } }";

/// GraphQL document for a title search. Relations (`themes`, `entries`) are
/// plain lists; `videos` is a connection and needs the custom `nodes` wrap.
/// Audio-only links are requested alongside videos: the fetcher converts to
/// MP3 anyway, so skipping the video payload saves most of the download.
const SEARCH_QUERY: &str = "query($title: String!) { animeConnection(pagination: {first: 5}, filter: {titleLike: $title}) { nodes { title { romaji english } themes { slug type entries { videos { nodes { link audio { link } } } } } } } }";

// --- domain types (waterfall output, used by property tests) ---

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Anime {
    pub name: String,
    pub english: Option<String>,
    pub anime_themes: Vec<AnimeTheme>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AnimeTheme {
    #[serde(rename = "type")]
    pub theme_type: String,
    pub slug: String,
    pub entries: Vec<ThemeEntry>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ThemeEntry {
    pub videos: Vec<Video>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Video {
    pub link: String,
}

// --- GraphQL wire types ---

#[derive(Debug, Deserialize)]
struct GqlResponse {
    data: Option<GqlData>,
    errors: Option<Vec<GqlError>>,
}

#[derive(Debug, Deserialize)]
struct GqlError {
    message: String,
}

#[derive(Debug, Deserialize)]
struct GqlData {
    #[serde(rename = "animeConnection")]
    connection: Option<GqlAnimeConnection>,
}

#[derive(Debug, Deserialize)]
struct GqlAnimeConnection {
    nodes: Vec<GqlAnime>,
}

#[derive(Debug, Deserialize)]
struct GqlAnime {
    title: GqlTitle,
    themes: Vec<GqlTheme>,
}

#[derive(Debug, Deserialize)]
struct GqlTitle {
    romaji: String,
    english: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GqlTheme {
    #[serde(rename = "type")]
    kind: String,
    slug: String,
    entries: Vec<GqlEntry>,
}

#[derive(Debug, Deserialize)]
struct GqlEntry {
    videos: GqlVideoConnection,
}

#[derive(Debug, Deserialize)]
struct GqlVideoConnection {
    nodes: Vec<GqlVideo>,
}

#[derive(Debug, Deserialize)]
struct GqlVideo {
    link: String,
    audio: Option<GqlAudio>,
}

#[derive(Debug, Deserialize)]
struct GqlAudio {
    link: String,
}

// --- AniList wire types (title-resolution fallback) ---

#[derive(Debug, Deserialize)]
struct AniListResponse {
    data: Option<AniListData>,
}

#[derive(Debug, Deserialize)]
struct AniListData {
    #[serde(rename = "Page")]
    page: Option<AniListPage>,
}

#[derive(Debug, Deserialize)]
struct AniListPage {
    media: Vec<AniListMedia>,
}

#[derive(Debug, Deserialize)]
struct AniListMedia {
    id: Option<i64>,
    title: AniListTitle,
}

#[derive(Debug, Deserialize)]
struct AniListTitle {
    romaji: Option<String>,
    english: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExtSiteResponse {
    data: Option<ExtSiteData>,
}

#[derive(Debug, Deserialize)]
struct ExtSiteData {
    #[serde(rename = "filterAnimeByExternalSite")]
    anime: Vec<GqlAnime>,
}

#[derive(Debug, Deserialize)]
struct NativeSearchResponse {
    data: Option<NativeSearchData>,
}

#[derive(Debug, Deserialize)]
struct NativeSearchData {
    search: Option<NativeSearchHits>,
}

#[derive(Debug, Deserialize)]
struct NativeSearchHits {
    anime: Option<NativeSearchAnime>,
}

#[derive(Debug, Deserialize)]
struct NativeSearchAnime {
    data: Vec<GqlAnime>,
}

/// Candidate titles to retry through AnimeThemes: romaji before english for
/// each result, deduped. AniList sorts its fuzzy results best-match first.
fn anilist_candidates(media: &[AniListMedia]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in media {
        for t in [&m.title.romaji, &m.title.english] {
            if let Some(s) = t.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && !out.iter().any(|c| c == s)
            {
                out.push(s.to_string());
            }
        }
    }
    out.truncate(6);
    out
}

fn into_anime(node: GqlAnime) -> Anime {
    Anime {
        name: node.title.romaji,
        english: node.title.english,
        anime_themes: node
            .themes
            .into_iter()
            .map(|theme| AnimeTheme {
                theme_type: theme.kind,
                slug: theme.slug,
                entries: theme
                    .entries
                    .into_iter()
                    .map(|entry| ThemeEntry {
                        videos: entry
                            .videos
                            .nodes
                            .into_iter()
                            .map(|video| Video {
                                link: match video.audio {
                                    Some(audio) => audio.link,
                                    None => video.link,
                                },
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

pub struct AnimeThemesScraper {
    client: Client,
}

impl AnimeThemesScraper {
    /// Create a new `AnimeThemesScraper` instance
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: api_client(),
        }
    }

    /// Measured on real pairs: correct picks score >= 0.79, junk fuzzy hits
    /// (Pokemon XY&Z for "Nonexistent Show Xyz") cluster around 0.59-0.65.
    /// 0.75 sits in the gap; a borderline miss just falls to the next source.
    pub const MIN_MATCH_SIMILARITY: f64 = 0.75;

    /// Select the best matching anime from search results, comparing the
    /// query against both the romaji and english titles (the stored "main"
    /// title is not always the one folder names resemble).
    #[must_use]
    pub fn select_best_match<'a>(anime_list: &'a [Anime], query: &str) -> Option<&'a Anime> {
        let query_lower = query.to_lowercase();
        let score = |anime: &Anime| {
            let romaji = strsim::jaro_winkler(&anime.name.to_lowercase(), &query_lower);
            let english = anime
                .english
                .as_ref()
                .map(|english| strsim::jaro_winkler(&english.to_lowercase(), &query_lower))
                .unwrap_or_default();
            romaji.max(english)
        };
        anime_list
            .iter()
            .filter(|anime| score(anime) >= Self::MIN_MATCH_SIMILARITY)
            .max_by(|a, b| score(a).total_cmp(&score(b)))
    }

    /// Select the best theme based on priority: OP1 > OP > first available
    #[must_use]
    pub fn select_best_theme(themes: &[AnimeTheme]) -> Option<&AnimeTheme> {
        if themes.is_empty() {
            return None;
        }

        // Priority 1: Look for OP1
        if let Some(theme) = themes.iter().find(|t| t.slug.to_uppercase() == "OP1") {
            return Some(theme);
        }

        // Priority 2: Look for any OP
        if let Some(theme) = themes.iter().find(|t| t.theme_type.to_uppercase() == "OP") {
            return Some(theme);
        }

        // Priority 3: Return first theme
        Some(&themes[0])
    }

    /// Extract video URL from theme
    fn extract_video_url(theme: &AnimeTheme) -> Option<String> {
        theme
            .entries
            .first()
            .and_then(|entry| entry.videos.first())
            .map(|video| video.link.clone())
    }

    async fn search_anime(&self, show_name: &str) -> Result<Option<Anime>> {
        let mut nodes = self.fetch_nodes(show_name).await?;

        // A miss usually means an English/localized or differently punctuated
        // variant of the title AnimeThemes indexes. Ask AniList (which searches
        // all title fields) and bridge the match into AnimeThemes.
        if nodes.is_empty() {
            // AnimeThemes' own search matches synonyms and spelling drift;
            // its hits join the scorer below rather than being taken blindly
            // (the Prisma☆Illya movie outranks the 2013 series in relevance).
            nodes = self.native_search(show_name).await?;
        }

        if nodes.is_empty() {
            let matches = self.resolve_via_anilist(show_name).await;
            if matches.is_empty() {
                tracing::info!("[AnimeThemes] AniList found no matches for: {show_name}");
            }

            // Bridge by AniList id, one id at a time in AniList's relevance
            // order: its top hit is the series, while batching every id would
            // mix specials/movies into the fuzzy scoring (ACCA -> "Regards").
            for id in matches.iter().filter_map(|m| m.id) {
                nodes = self.fetch_nodes_by_anilist_id(id).await?;
                if !nodes.is_empty() {
                    tracing::info!("[AnimeThemes] Resolved '{show_name}' via AniList id {id}");
                    break;
                }
            }

            // Fall back to canonical title strings for shows whose external
            // links AnimeThemes hasn't indexed.
            if nodes.is_empty() {
                for candidate in anilist_candidates(&matches) {
                    nodes = self.fetch_nodes(&candidate).await?;
                    if !nodes.is_empty() {
                        tracing::info!(
                            "[AnimeThemes] Resolved '{show_name}' via AniList as '{candidate}'"
                        );
                        break;
                    }
                }
            }
        }

        let anime: Vec<Anime> = nodes.into_iter().map(into_anime).collect();
        let best_match = Self::select_best_match(&anime, show_name);

        if let Some(anime) = best_match {
            tracing::info!(
                "[AnimeThemes] Best match: {} (with {} themes)",
                anime.name,
                anime.anime_themes.len()
            );
        } else {
            tracing::info!("[AnimeThemes] No matching anime found for: {}", show_name);
        }

        Ok(best_match.cloned())
    }

    /// One AnimeThemes `titleLike` lookup. Returns an empty list on a miss or a
    /// non-success status, so the caller can treat both as "not found here".
    async fn fetch_nodes(&self, title: &str) -> Result<Vec<GqlAnime>> {
        tracing::info!("[AnimeThemes] GraphQL search for: {}", title);

        let body = json!({ "query": SEARCH_QUERY, "variables": { "title": title } });
        let response = retry_with_backoff(
            Config::MAX_RETRY_ATTEMPTS,
            Config::RETRY_BACKOFF_FACTOR,
            1000,
            || async {
                self.client
                    .post(GRAPHQL_URL)
                    .json(&body)
                    .send()
                    .await
                    .context("Failed to send request to AnimeThemes GraphQL API")
            },
        )
        .await?;

        let status = response.status();
        if !status.is_success() {
            tracing::warn!("[AnimeThemes] API returned non-success status: {}", status);
            return Ok(Vec::new());
        }

        let payload: GqlResponse = response
            .json()
            .await
            .context("Failed to parse AnimeThemes API response")?;

        if let Some(errors) = &payload.errors {
            for error in errors {
                tracing::warn!("[AnimeThemes] GraphQL error: {}", error.message);
            }
        }

        let nodes = payload
            .data
            .and_then(|data| data.connection)
            .map(|connection| connection.nodes)
            .unwrap_or_default();
        tracing::info!("[AnimeThemes] Found {} anime results", nodes.len());
        Ok(nodes)
    }

    /// AnimeThemes' fuzzy search (titles + synonyms), hits in relevance
    /// order. Empty list on miss or non-success; network errors propagate.
    async fn native_search(&self, query: &str) -> Result<Vec<GqlAnime>> {
        let body = json!({ "query": NATIVE_SEARCH_QUERY, "variables": { "q": query } });
        let response = retry_with_backoff(
            Config::MAX_RETRY_ATTEMPTS,
            Config::RETRY_BACKOFF_FACTOR,
            1000,
            || async {
                self.client
                    .post(GRAPHQL_URL)
                    .json(&body)
                    .send()
                    .await
                    .context("Failed to send native search request to AnimeThemes")
            },
        )
        .await?;

        if !response.status().is_success() {
            tracing::warn!(
                "[AnimeThemes] native search returned status {}",
                response.status()
            );
            return Ok(Vec::new());
        }

        let Ok(payload) = response.json::<NativeSearchResponse>().await else {
            tracing::warn!("[AnimeThemes] native search response was not valid JSON");
            return Ok(Vec::new());
        };
        let nodes = payload
            .data
            .and_then(|data| data.search)
            .and_then(|search| search.anime)
            .map(|anime| anime.data)
            .unwrap_or_default();
        tracing::info!("[AnimeThemes] native search returned {} hits", nodes.len());
        Ok(nodes)
    }

    /// AnimeThemes rows linked to one AniList id. Best-effort: a failed
    /// lookup means "no bridge" and returns empty, so the fallbacks below
    /// (other ids, then title strings) can still run.
    async fn fetch_nodes_by_anilist_id(&self, id: i64) -> Result<Vec<GqlAnime>> {
        let body = json!({ "query": EXT_SITE_QUERY, "variables": { "ids": [id] } });
        let response = retry_with_backoff(
            Config::MAX_RETRY_ATTEMPTS,
            Config::RETRY_BACKOFF_FACTOR,
            1000,
            || async {
                self.client
                    .post(GRAPHQL_URL)
                    .json(&body)
                    .send()
                    .await
                    .context("Failed to send AniList-id bridge request to AnimeThemes")
            },
        )
        .await?;

        if !response.status().is_success() {
            tracing::warn!(
                "[AnimeThemes] external-site bridge returned status {}",
                response.status()
            );
            return Ok(Vec::new());
        }

        let Ok(payload) = response.json::<ExtSiteResponse>().await else {
            tracing::warn!("[AnimeThemes] external-site bridge response was not valid JSON");
            return Ok(Vec::new());
        };
        let nodes = payload.data.map(|data| data.anime).unwrap_or_default();
        tracing::info!(
            "[AnimeThemes] external-site bridge found {} anime",
            nodes.len()
        );
        Ok(nodes)
    }

    /// Fuzzy AniList matches (ids + titles) for the folder name. Best-effort:
    /// any failure yields an empty list, so resolution never blocks a lookup.
    async fn resolve_via_anilist(&self, show_name: &str) -> Vec<AniListMedia> {
        let body = json!({ "query": ANILIST_QUERY, "variables": { "search": show_name } });
        let response = retry_with_backoff(
            Config::MAX_RETRY_ATTEMPTS,
            Config::RETRY_BACKOFF_FACTOR,
            1000,
            || async {
                self.client
                    .post(ANILIST_URL)
                    .json(&body)
                    .send()
                    .await
                    .context("Failed to send request to AniList GraphQL API")
            },
        )
        .await;

        match response {
            Ok(response) if response.status().is_success() => {
                let Ok(payload) = response.json::<AniListResponse>().await else {
                    tracing::warn!("[AnimeThemes] AniList response was not valid JSON");
                    return Vec::new();
                };
                payload
                    .data
                    .and_then(|data| data.page)
                    .map(|page| page.media)
                    .unwrap_or_default()
            }
            Ok(response) => {
                tracing::warn!(
                    "[AnimeThemes] AniList returned status {}",
                    response.status()
                );
                Vec::new()
            }
            Err(error) => {
                tracing::warn!("[AnimeThemes] AniList lookup failed: {:#}", error);
                Vec::new()
            }
        }
    }
}

impl Default for AnimeThemesScraper {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ThemeScraper for AnimeThemesScraper {
    async fn find_theme(&self, show_name: &str) -> Result<Vec<ThemeSource>> {
        tracing::info!("[AnimeThemes] Starting search for: {}", show_name);

        // Search for anime
        let Some(anime) = self.search_anime(show_name).await? else {
            tracing::info!("[AnimeThemes] No anime found for: {}", show_name);
            return Ok(Vec::new());
        };

        // Select best theme
        let Some(theme) = Self::select_best_theme(&anime.anime_themes) else {
            tracing::warn!("[AnimeThemes] No suitable theme found for: {}", anime.name);
            return Ok(Vec::new());
        };

        tracing::info!(
            "[AnimeThemes] Selected theme: {} ({})",
            theme.slug,
            theme.theme_type
        );

        // Extract video URL
        let Some(video_url) = Self::extract_video_url(theme) else {
            tracing::warn!("[AnimeThemes] No video URL found for theme: {}", theme.slug);
            return Ok(Vec::new());
        };

        tracing::info!("[AnimeThemes] Video URL: {}", video_url);

        Ok(vec![ThemeSource::Http {
            url: video_url,
            referer: Some("https://animethemes.moe/"),
        }])
    }

    fn source_name(&self) -> &'static str {
        "AnimeThemes"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_graphql_payload_preferring_audio_link() {
        // Trimmed capture of a live `91 Days` response (2026-12).
        let payload = r#"{
            "data": {"animeConnection": {"nodes": [{
                "title": {"romaji": "91 Days", "english": null},
                "themes": [
                    {"slug": "ED1", "type": "ED", "entries": [
                        {"videos": {"nodes": [
                            {"link": "https://v.animethemes.moe/91Days-ED1.webm",
                             "audio": {"link": "https://a.animethemes.moe/91Days-ED1.ogg"}}
                        ]}}
                    ]},
                    {"slug": "OP1", "type": "OP", "entries": [
                        {"videos": {"nodes": [
                            {"link": "https://v.animethemes.moe/91Days-OP1.webm",
                             "audio": {"link": "https://a.animethemes.moe/91Days-OP1.ogg"}}
                        ]}}
                    ]}
                ]
            }]}}
        }"#;
        let response: GqlResponse = serde_json::from_str(payload).unwrap();
        let anime: Vec<Anime> = response
            .data
            .unwrap()
            .connection
            .unwrap()
            .nodes
            .into_iter()
            .map(into_anime)
            .collect();

        let best = AnimeThemesScraper::select_best_match(&anime, "91 Days").unwrap();
        assert_eq!(best.name, "91 Days");

        let theme = AnimeThemesScraper::select_best_theme(&best.anime_themes).unwrap();
        assert_eq!(theme.slug, "OP1");
        assert_eq!(
            AnimeThemesScraper::extract_video_url(theme).as_deref(),
            Some("https://a.animethemes.moe/91Days-OP1.ogg")
        );
    }

    #[test]
    fn graphql_error_response_is_no_results() {
        let payload = r#"{"data": null, "errors": [{"message": "boom"}]}"#;
        let response: GqlResponse = serde_json::from_str(payload).unwrap();
        let nodes = response
            .data
            .and_then(|data| data.connection)
            .map(|connection| connection.nodes)
            .unwrap_or_default();
        assert!(nodes.is_empty());
    }

    #[test]
    fn english_aware_scoring_picks_series_over_season_two() {
        let s1 = Anime {
            name: "Shin no Nakama ja Nai to Yuusha no Party wo Oidasareta node".into(),
            english: Some("Banished from the Hero's Party, I Decided to Live a Quiet Life".into()),
            anime_themes: vec![],
        };
        let mut s2 = s1.clone();
        s2.name.push_str(" 2nd");
        s2.english = s2.english.map(|e| format!("{e} Season 2"));
        let candidates = vec![s2.clone(), s1.clone()];
        // Romaji is identical; only the english titles separate them.
        let best = AnimeThemesScraper::select_best_match(
            &candidates,
            "Banished From the Hero's Party, I Decided To Live a Quiet Life",
        )
        .unwrap();
        assert_eq!(best.name, s1.name);
    }

    #[test]
    fn unrelated_fuzzy_hit_is_rejected() {
        let hit = Anime {
            name: "Pokemon XY&Z".into(),
            english: None,
            anime_themes: vec![],
        };
        assert!(
            AnimeThemesScraper::select_best_match(&[hit], "Nonexistent Show Xyz").is_none(),
            "a junk folder name must not download an unrelated theme"
        );
    }

    #[test]
    fn parses_native_search_payload_into_nodes() {
        // Trimmed live `FateZero` response (2026-12): hits in relevance order.
        let payload = r#"{"data":{"search":{"anime":{"data":[
            {"title":{"romaji":"Fate/Zero","english":null},"themes":[
                {"slug":"OP1","type":"OP","entries":[
                    {"videos":{"nodes":[{"link":"https://v.animethemes.moe/FateZero-OP1.webm",
                      "audio":{"link":"https://a.animethemes.moe/FateZero-OP1.ogg"}}]}}]}]
            }]}}}}"#;
        let response: NativeSearchResponse = serde_json::from_str(payload).unwrap();
        let nodes = response.data.unwrap().search.unwrap().anime.unwrap().data;
        assert_eq!(nodes.len(), 1);
        let anime = into_anime(nodes.into_iter().next().unwrap());
        assert_eq!(anime.name, "Fate/Zero");
        let theme = AnimeThemesScraper::select_best_theme(&anime.anime_themes).unwrap();
        assert_eq!(theme.slug, "OP1");
        assert_eq!(
            AnimeThemesScraper::extract_video_url(theme).as_deref(),
            Some("https://a.animethemes.moe/FateZero-OP1.ogg")
        );
    }

    #[test]
    fn anilist_candidates_orders_romaji_then_english_and_dedups() {
        let media = vec![
            AniListMedia {
                id: Some(13161),
                title: AniListTitle {
                    romaji: Some("ACCA: 13-ku Kansatsu-ka".into()),
                    english: Some("ACCA: 13-Territory Inspection Dept.".into()),
                },
            },
            AniListMedia {
                id: None,
                title: AniListTitle {
                    romaji: Some("ACCA: 13-ku Kansatsu-ka".into()),
                    english: None,
                },
            },
        ];
        assert_eq!(
            anilist_candidates(&media),
            vec![
                "ACCA: 13-ku Kansatsu-ka",
                "ACCA: 13-Territory Inspection Dept."
            ]
        );
    }

    #[test]
    fn parses_anilist_payload_into_candidates() {
        let payload = r#"{"data":{"Page":{"media":[
            {"id":13161,"title":{"romaji":"Kimi no Na wa.","english":"Your Name."}}
        ]}}}"#;
        let response: AniListResponse = serde_json::from_str(payload).unwrap();
        let candidates = anilist_candidates(&response.data.unwrap().page.unwrap().media);
        assert_eq!(candidates, vec!["Kimi no Na wa.", "Your Name."]);
    }
}
