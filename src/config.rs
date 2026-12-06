use std::sync::LazyLock;

/// Configuration constants for Show Theme CLI
pub struct Config;

impl Config {
    /// Minimum file size in bytes (500KB)
    pub const MIN_FILE_SIZE_BYTES: u64 = 500_000;

    /// Maximum theme file size (20 MB): user uploads on archive.org-style
    /// hosts include whole-movie audio rips; no real OP/ED comes close.
    pub const MAX_THEME_FILE_BYTES: u64 = 20_000_000;

    /// Fuzzy title fallbacks must resemble the folder name: measured real
    /// picks score >= 0.79, junk hits (Pokemon XY&Z, "be human" for Ghost in
    /// the Shell) cluster at 0.59-0.65. A borderline miss only costs a
    /// fall-through, never a wrong download.
    pub const MIN_TITLE_SIMILARITY: f64 = 0.75;

    /// Default network timeout in seconds
    pub const DEFAULT_TIMEOUT_SEC: u64 = 30;

    /// Download timeout in seconds
    pub const DOWNLOAD_TIMEOUT_SEC: u64 = 60;
    /// Flat-playlist YouTube searches fetch the full results page (the
    /// `ytsearch:` endpoint is bot-throttled); a stalled one is skipped like
    /// any failed query, and 30 s covers the throttled ~15 s page scrape.
    pub const YT_SEARCH_TIMEOUT_SEC: u64 = 30;

    /// CDN download timeout in seconds (for streaming large video files)
    /// 3 minutes is generous for a ~10MB webm; if it stalls, fall through to next source
    pub const CDN_DOWNLOAD_TIMEOUT_SEC: u64 = 180;

    /// Audio bitrate for MP3 conversion
    pub const AUDIO_BITRATE: &str = "320k";

    /// Audio codec for `FFmpeg`
    pub const AUDIO_CODEC: &str = "libmp3lame";

    /// Maximum video duration in seconds (10 minutes)
    pub const MAX_VIDEO_DURATION_SEC: u64 = 600;

    /// Minimum rate limit delay in milliseconds
    pub const RATE_LIMIT_MIN_DELAY_MS: u64 = 1000;

    /// Maximum rate limit delay in milliseconds
    pub const RATE_LIMIT_MAX_DELAY_MS: u64 = 3000;

    /// Maximum retry attempts for failed operations
    pub const MAX_RETRY_ATTEMPTS: u32 = 3;

    /// Retry backoff factor for exponential backoff
    pub const RETRY_BACKOFF_FACTOR: f64 = 2.0;

    /// `FFmpeg` operation timeout in seconds
    pub const FFMPEG_TIMEOUT_SEC: u64 = 60;

    /// Valid theme file extensions
    pub const THEME_EXTENSIONS: &[&str] = &[".mp3", ".flac", ".wav"];
}

/// User-Agent header for HTTP requests (dynamically includes version from Cargo.toml)
pub static USER_AGENT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "audio-theme-downloader/{} (https://github.com/audio-theme-downloader/audio-theme-downloader)",
        env!("CARGO_PKG_VERSION")
    )
});
