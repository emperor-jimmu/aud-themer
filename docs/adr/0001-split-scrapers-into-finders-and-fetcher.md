# 1. Split scrapers into finders and a single theme fetcher

Every scraper used to own its full search-and-download path (`search_and_download(show, path, dry_run) -> bool`), which duplicated the stream → temp-file → ffmpeg-convert → cleanup epilogue across all four sources with silently divergent HTTP clients, error semantics, and no size validation. We decided scrapers only *find* — `find_theme` returns a priority-ordered list of theme sources — and one deep `ThemeFetcher` module owns *all* acquisition (HTTP streaming and the yt-dlp path alike), conversion, the 500 KB size guard, and temp-file lifecycle. The finder/fetch split is what lets `dry_run`, the theme-music path policy, and the search-name sanitization live in exactly one place (the orchestrator).

## Considered Options

- Keep one `search_and_download` method that calls a shared pipeline internally — rejected: `dry_run` and output-path policy would still be per-scraper concerns.
- Return a single best candidate per find — rejected: would lose YouTube's behavior of trying further search queries when a download fails; `Vec<ThemeSource>` preserves it (YouTube now searches its queries eagerly, but only for shows that already missed every prior source, since YouTube is last in every waterfall).
- Incremental migration with delegating shims — rejected: a big-bang interface flip is cheap in a ~2.8k-line crate; the compiler finds every call site.

## Consequences

- Sub-500 KB downloads now fail the fetch and continue the waterfall instead of silently counting as success (the `validate_file_size` guard had zero callers before).
- Tests cross two seams: a fake `ThemeScraper` returning source lists, and a fake `ThemeFetcher`; the real fetcher is tested against a local TCP responder, with the ffmpeg-dependent branch skipped when the binary is absent (CI's test job installs neither ffmpeg nor yt-dlp).
- `--cookies-from-browser` is threaded into both `YouTubeScraper` (search) and `ThemePipeline` (download) until a `CookieSource` extraction makes it one concern.
