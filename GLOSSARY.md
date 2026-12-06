# Audio Theme Downloader

Downloads one theme song per TV-show/anime folder, choosing among multiple online sources in priority order.

## Language

**Show folder**:
A directory on disk named after one show; the unit of processing.
_Avoid_: series folder, album folder

**Search name**:
The show's folder name with the year stripped and search-unsafe characters removed — the single canonical form every source is queried with.
_Avoid_: cleaned name, sanitized title

**Theme**:
The opening-theme audio file belonging to one show.

**Theme file**:
The theme as stored on disk, inside the show folder's theme-music directory.
_Avoid_: track, song file

**Theme source**:
A description of where one copy of a theme can be acquired, as reported by a scraper. Several theme sources may exist for one show, ranked by priority.
_Avoid_: download link, media URL (when meaning the ranked whole)

**Scraper**:
A source of knowledge: finds theme sources for a show. A scraper never acquires anything.
_Avoid_: finder, downloader

**Theme fetcher**:
The acquirer: turns a ranked list of theme sources into a theme file on disk, trying sources in priority order until one sticks.
_Avoid_: downloader module, pipeline (when meaning the whole responsibility)

**Scraper waterfall**:
The ordered attempt across scrapers for one show; a source missing, failing, or delivering an unusable theme moves to the next source rather than aborting the show.
_Avoid_: fallback chain, retry loop

**Dry run**:
A processing mode in which the waterfall runs its searches and reports which source would win, without any theme being fetched or written.
_Avoid_: simulation flag (it is a mode, not a per-scraper behavior)

**Force mode**:
Re-download behavior: an existing theme file is deleted and replaced rather than the show being skipped.
_Avoid_: overwrite flag

**Existing theme**:
A theme file already present for a show, detected across all accepted audio extensions; makes a show skippable unless force mode is on.
