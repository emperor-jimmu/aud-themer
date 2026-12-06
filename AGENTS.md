# AGENTS.md

## Commands

```sh
cargo build                        # debug build (also fetches deps)
cargo build --release              # release build
cargo run --release -- <INPUT_DIR> [OPTIONS]
cargo check                        # typecheck only
cargo clippy -- -D warnings        # lint (all warnings are errors)
cargo fmt                          # format
cargo test                         # all tests
cargo test <name>                  # single test by name
cargo test --test properties_utils # single test file (module)
```

No Makefile, Taskfile, or justfile — plain `cargo` only.

## External Runtime Dependencies (must be on PATH)

- `ffmpeg` — required
- `yt-dlp` — required

## Architecture

Single crate with one lib (`src/lib.rs`) and one binary (`src/main.rs`).

```
src/
  main.rs          # CLI (clap derive), scraper init, calls Orchestrator
  lib.rs           # re-exports modules; validate_input_path()
  config.rs        # global constants (timeouts, size limits, bitrate)
  orchestrator.rs  # iterates scrapers in waterfall order; mode-agnostic
  ffmpeg.rs        # FFmpeg subprocess: audio extraction → MP3 320kbps
  fetcher.rs       # ThemeFetcher seam: stream → temp → ffmpeg → size validate
  rate_limiter.rs  # 1–3 s random delay per source
  retry.rs         # exponential backoff, max 3 attempts, factor 2.0
  subprocess.rs    # run_captured(): the only place external binaries spawn
  utils.rs         # strip_year_from_show_name, sanitize_for_subprocess, validate_file_size
  scrapers/
    mod.rs              # ThemeScraper trait (async_trait) + ScraperOutcome enum
    anime_themes.rs     # animethemes.moe GraphQL API + native-search/AniList bridge
    archive_org.rs      # archive.org title-scoped advancedsearch + sized metadata picks
    tv_tunes.rs         # televisiontunes.com REST (playInBar-embedded mp3s)
    wikimedia_commons.rs # commons.wikimedia.org MediaWiki generator search
    youtube.rs          # yt-dlp subprocess
```

## Key Quirks

- **Rust edition 2024** — requires Rust 1.85+. `let` chain syntax (`if !x && let Err(e) = ...`) is used in `orchestrator.rs`.
- **`Cargo.lock` is gitignored** — unusual for a binary crate; no reproducible lockfile.
- **`ThemeScraper` finders only** (ADR-0001 in `docs/adr/`): `find_theme()` returns a priority-ordered `Vec<ThemeSource>` (`Http { url, referer }` | `YouTube { video_id }`); empty = not found (waterfall continues), `Err` = search failed (waterfall also continues). Acquisition is the separate `fetcher::ThemeFetcher` seam — `ThemePipeline` is the real adapter, tests use a fake.
- **Dry run is an orchestrator concern**: it never calls the fetcher; scrapers have no `dry_run` parameter.
- **Search name is year-stripped only**: `ShowFolder.search_name` = trailing `(year)` / `{tvdb-…}` tags stripped from the raw folder name — spelling and punctuation (apostrophes, `!`) are preserved, because AniList full-text search and AnimeThemes' exact `titleLike` depend on them. The stripped year is still surfaced as `ShowFolder.year`, which YouTube's ladder uses for a disambiguating first query ("Ironheart 2025 theme song"). `sanitize_for_subprocess` still guards yt-dlp arguments (argv passes without a shell, so `'`/`!` are safe there).
- **Scraper waterfall order** is set in `main.rs::init_scrapers()` based on `--mode`; `Orchestrator` is mode-agnostic.
- **`sanitize_for_subprocess`** rejects shell metacharacters (`;|&\`<>$`), path traversal (`..`), and strings > 200 chars.
- **File validation**: the fetcher enforces the 500 KB minimum **and the 20 MB maximum** (`MAX_THEME_FILE_BYTES`, checked from `Content-Length` before writing and re-checked mid-stream) on every HTTP download — archive.org items include whole-movie audio rips; a failing size means the source fails and the waterfall continues. Existing-theme scan accepts `.mp3`/`.flac`/`.wav`; YouTube results are capped at 10 minutes during search.
- **YouTube solver failures are fatal to the source**: if yt-dlp reports `n challenge solving failed` / `Only images are available` (broken or stale JS-solver environment), the fetcher aborts YouTube after the first candidate with an update hint instead of retrying every candidate.
- **Subprocess commands are values**: argv is built by pure builders (`ffmpeg::convert_args`, `youtube::ytdlp_search_args`, `fetcher::ytdlp_download_args`) and executed only via `subprocess::run_captured`, which **kills and reaps the child when its timeout elapses** (a cancelled output-collect alone would orphan it). yt-dlp search hits the plain `/results?search_query=` URL with `--flat-playlist` (listing only, no per-result player extraction; the `ytsearch:` prefix endpoint is bot-throttled and silently zero-hit), bounded by `YT_SEARCH_TIMEOUT_SEC` (timeout = skip query, not abort).
- **Rate limiter is per-source-name** — each scraper has its own independent delay.

## Tests

- All active property tests are `tests/properties_*.rs` at the `tests/` root (`properties_fetcher.rs` runs the real `ThemePipeline` against a local TCP responder; the ffmpeg-dependent branch is CI-safe without ffmpeg).
- `tests/integration/`, `tests/unit/`, `tests/properties/` subdirectories contain only Python `__pycache__` — remnants of a prior Python implementation, no Rust tests inside.
- Property tests use `proptest` 1.5.

## CI

CI (`.github/workflows/main.yml`) runs on push to `main`: a `cargo test` job, then **builds + publishes releases**. There is no CI step for `cargo clippy` or `cargo fmt` — run these locally before merging.
