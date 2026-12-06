use crate::config::Config;
use crate::fetcher::{ThemeFetcher, ThemePipeline};
use crate::rate_limiter::RateLimiter;
use crate::scrapers::ThemeScraper;
use crate::utils::{
    extract_year_tag, get_file_size_formatted, strip_year_from_show_name, validate_show_name,
};
use anyhow::Result;
use colored::Colorize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Configuration for the orchestrator
#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    /// Overwrite existing theme files
    pub force: bool,
    /// Simulate operations without downloading
    pub dry_run: bool,
    /// Enable verbose/debug logging
    pub verbose: bool,
    /// Network timeout in seconds
    pub timeout: u64,
}

/// Aggregated processing results
#[derive(Debug, Clone, Default)]
pub struct ProcessingResults {
    /// Number of successfully downloaded themes
    pub success: u32,
    /// Number of skipped shows (already have themes)
    pub skipped: u32,
    /// Number of failed shows (all sources failed)
    pub failed: u32,
}

/// Represents a show folder to be processed
#[derive(Debug, Clone)]
pub struct ShowFolder {
    /// Full path to the show folder
    pub path: PathBuf,
    /// Original folder name
    pub name: String,
    /// The canonical search name: year stripped and search-unsafe characters
    /// removed (ADR-0001 — scrapers never sanitize themselves)
    pub search_name: String,
    /// Release year from a trailing "(2025)" tag, for disambiguating generic
    /// show names where sources support it
    pub year: Option<String>,
}

impl ShowFolder {
    /// Directory where the theme file lives
    #[must_use]
    pub fn theme_dir(&self) -> PathBuf {
        self.path.join("theme-music")
    }

    /// Path of the final theme file
    #[must_use]
    pub fn theme_path(&self) -> PathBuf {
        self.theme_dir().join("theme.mp3")
    }

    /// Name of an existing theme file, across all accepted extensions
    #[must_use]
    pub fn existing_theme(&self) -> Option<String> {
        let dir = self.theme_dir();
        Config::THEME_EXTENSIONS.iter().find_map(|ext| {
            let theme_file = format!("theme{ext}");
            dir.join(&theme_file).exists().then_some(theme_file)
        })
    }
}

/// Main orchestrator that coordinates directory scanning, scraper searching,
/// and theme acquisition through the `ThemeFetcher` seam
pub struct Orchestrator {
    /// List of scrapers to try in priority order
    scrapers: Vec<Box<dyn ThemeScraper>>,
    /// Acquisition seam: turns found theme sources into a file on disk
    fetcher: Arc<dyn ThemeFetcher>,
    /// Rate limiter to prevent overwhelming sources
    rate_limiter: RateLimiter,
    /// Configuration options
    config: OrchestratorConfig,
    /// Accumulated results
    results: ProcessingResults,
    /// Cancellation flag (set by Ctrl+C handler)
    cancel_flag: Arc<AtomicBool>,
}

impl Orchestrator {
    /// Create a new orchestrator using the real theme pipeline
    #[must_use]
    pub fn new(config: OrchestratorConfig, scrapers: Vec<Box<dyn ThemeScraper>>) -> Self {
        Self::with_fetcher(
            config,
            scrapers,
            Arc::new(ThemePipeline::new(None)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// Create a new orchestrator with an explicit fetcher and cancellation flag
    #[must_use]
    pub fn with_fetcher(
        config: OrchestratorConfig,
        scrapers: Vec<Box<dyn ThemeScraper>>,
        fetcher: Arc<dyn ThemeFetcher>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Self {
        let rate_limiter = RateLimiter::new();

        Self {
            scrapers,
            fetcher,
            rate_limiter,
            config,
            results: ProcessingResults::default(),
            cancel_flag,
        }
    }

    /// Get the current processing results
    #[must_use]
    pub const fn results(&self) -> &ProcessingResults {
        &self.results
    }

    /// Process a directory containing show folders
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be read or if there are critical I/O failures.
    pub async fn process_directory(&mut self, input_dir: &Path) -> Result<()> {
        let show_folders = Self::scan_directory(input_dir)?;

        if show_folders.is_empty() {
            println!(
                "{}",
                "No series folders found in the input directory.".yellow()
            );
            return Ok(());
        }

        println!(
            "\n{} {} show folders\n",
            "Found".green().bold(),
            show_folders.len()
        );

        let total = show_folders.len();
        for (index, show_folder) in show_folders.iter().enumerate() {
            if self.cancel_flag.load(Ordering::SeqCst) {
                tracing::info!("Cancellation requested, stopping after {} shows", index);
                println!(
                    "\n{} Stopped by user after processing {}/{} shows",
                    "⚠".yellow(),
                    index,
                    total
                );
                break;
            }

            let folder_num = index + 1;
            self.process_show(show_folder, folder_num, total).await;
        }

        self.display_summary();

        Ok(())
    }

    /// Scan directory and return list of show folders
    fn scan_directory(input_dir: &Path) -> Result<Vec<ShowFolder>> {
        tracing::info!("Scanning directory: {}", input_dir.display());

        let mut show_folders = Vec::new();
        let entries = fs::read_dir(input_dir)?;

        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(err) => {
                    tracing::warn!("Failed to read directory entry: {}", err);
                    eprintln!(
                        "{} Failed to read directory entry: {}",
                        "Warning:".yellow(),
                        err
                    );
                    continue;
                }
            };

            let path = entry.path();
            if !path.is_dir() {
                continue;
            }

            let name = match path.file_name() {
                Some(n) => n.to_string_lossy().to_string(),
                None => continue,
            };

            if !validate_show_name(&name) {
                tracing::warn!("Skipping folder '{}': invalid or too long name", name);
                eprintln!(
                    "{} Skipping folder '{}': invalid or too long name",
                    "Warning:".yellow(),
                    name
                );
                continue;
            }

            let search_name = strip_year_from_show_name(&name);
            let year = extract_year_tag(&name);
            tracing::debug!(
                "Found show folder: {} (search: {}, year: {:?})",
                name,
                search_name,
                year
            );

            show_folders.push(ShowFolder {
                path,
                name,
                search_name,
                year,
            });
        }

        show_folders.sort_by(|a, b| a.name.cmp(&b.name));

        tracing::info!("Found {} show folders", show_folders.len());
        Ok(show_folders)
    }

    /// Process a single show folder
    async fn process_show(&mut self, show_folder: &ShowFolder, folder_num: usize, total: usize) {
        tracing::info!(
            "Processing show {}/{}: {} (search name: {})",
            folder_num,
            total,
            show_folder.name,
            show_folder.search_name
        );

        println!(
            "{} {}/{} - {}",
            "Processing".cyan().bold(),
            folder_num,
            total,
            show_folder.name.bold()
        );

        if let Some(existing_theme) = show_folder.existing_theme() {
            if self.config.force {
                tracing::info!("Force mode: deleting existing theme: {}", existing_theme);
                println!(
                    "  {} Deleting existing theme: {}",
                    "⚠".yellow(),
                    existing_theme
                );
                if let Err(err) = fs::remove_file(show_folder.theme_dir().join(&existing_theme)) {
                    tracing::error!("Failed to delete existing theme: {}", err);
                    eprintln!(
                        "  {} Failed to delete existing theme: {}",
                        "Error:".red(),
                        err
                    );
                    self.results.failed += 1;
                    return;
                }
            } else {
                tracing::info!("Skipping - already has theme: {}", existing_theme);
                println!("  {} Already has theme: {}", "⊘".yellow(), existing_theme);
                self.results.skipped += 1;
                return;
            }
        }

        let theme_path = show_folder.theme_path();

        // Ensure the theme-music directory exists before any acquisition
        if !self.config.dry_run
            && let Err(err) = fs::create_dir_all(show_folder.theme_dir())
        {
            tracing::error!("Failed to create theme-music directory: {}", err);
            eprintln!(
                "  {} Failed to create theme-music directory: {}",
                "Error:".red(),
                err
            );
            self.results.failed += 1;
            return;
        }

        // Scraper waterfall: find sources, then hand them to the fetcher
        for scraper in &self.scrapers {
            let source_name = scraper.source_name();
            tracing::info!("Attempting scraper: {}", source_name);
            println!("  {} Trying {}...", "→".cyan(), source_name);

            // Apply rate limiting (skip in dry run to speed up)
            if !self.config.dry_run {
                self.rate_limiter.wait_if_needed(source_name).await;
            }

            match scraper
                .find_theme_with_year(&show_folder.search_name, show_folder.year.as_deref())
                .await
            {
                Ok(sources) if sources.is_empty() => {
                    tracing::info!("Not found at {}", source_name);
                    println!("  {} Not found at {}", "✗".red(), source_name);
                }
                Ok(sources) => {
                    if self.config.dry_run {
                        tracing::info!(
                            "Dry run: would download {} theme source(s) from {}",
                            sources.len(),
                            source_name
                        );
                        println!(
                            "  {} Would download from {}",
                            "✓".green().bold(),
                            source_name.green()
                        );
                        self.results.success += 1;
                        return;
                    }

                    match self.fetcher.fetch(&sources, &theme_path).await {
                        Ok(()) => {
                            let file_size = get_file_size_formatted(&theme_path);
                            tracing::info!(
                                "Successfully downloaded from {} ({})",
                                source_name,
                                file_size
                            );
                            println!(
                                "  {} Downloaded from {} ({})",
                                "✓".green().bold(),
                                source_name.green(),
                                file_size
                            );
                            self.results.success += 1;
                            return;
                        }
                        Err(err) => {
                            tracing::error!("Acquisition failed for {}: {}", source_name, err);
                            eprintln!("  {} {} failed: {}", "✗".red(), source_name, err);
                        }
                    }
                }
                Err(err) => {
                    tracing::error!("Error with {}: {}", source_name, err);
                    eprintln!("  {} Error with {}: {}", "✗".red(), source_name, err);
                }
            }
        }

        tracing::warn!("Failed to find theme for: {}", show_folder.name);
        println!("  {} Failed to find theme", "✗".red().bold());
        self.results.failed += 1;
    }

    /// Display summary of processing results
    fn display_summary(&self) {
        println!("\n{}", "═".repeat(50));
        println!("{}", "Summary".bold().cyan());
        println!("{}", "═".repeat(50));
        println!(
            "  {} Successful downloads: {}",
            "✓".green(),
            self.results.success
        );
        println!(
            "  {} Skipped (already have theme): {}",
            "⊘".yellow(),
            self.results.skipped
        );
        println!(
            "  {} Failed (not found): {}",
            "✗".red(),
            self.results.failed
        );
        println!("{}", "═".repeat(50));
    }
}
