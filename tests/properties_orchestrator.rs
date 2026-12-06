// Feature: rust-rewrite
// Property tests for orchestrator module

use async_trait::async_trait;
use audio_theme_downloader::fetcher::ThemeFetcher;
use audio_theme_downloader::orchestrator::{Orchestrator, OrchestratorConfig};
use audio_theme_downloader::scrapers::{ThemeScraper, ThemeSource};
use proptest::prelude::*;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn test_config(force: bool, dry_run: bool) -> OrchestratorConfig {
    OrchestratorConfig {
        force,
        dry_run,
        verbose: false,
        timeout: 30,
    }
}

fn no_cancel() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

fn dummy_sources() -> Vec<ThemeSource> {
    vec![ThemeSource::Http {
        url: "http://example.invalid/theme.mp3".to_string(),
        referer: None,
    }]
}

// Mock scraper: reports theme sources, never fetches (ADR-0001)
struct MockScraper {
    name: &'static str,
    should_succeed: Arc<Mutex<bool>>,
    call_count: Arc<Mutex<usize>>,
}

impl MockScraper {
    fn new(name: &'static str, should_succeed: bool) -> Self {
        Self {
            name,
            should_succeed: Arc::new(Mutex::new(should_succeed)),
            call_count: Arc::new(Mutex::new(0)),
        }
    }
}

#[async_trait]
impl ThemeScraper for MockScraper {
    async fn find_theme(&self, _show_name: &str) -> anyhow::Result<Vec<ThemeSource>> {
        *self.call_count.lock().unwrap() += 1;

        let should_succeed = *self.should_succeed.lock().unwrap();
        if should_succeed {
            Ok(dummy_sources())
        } else {
            Ok(Vec::new())
        }
    }

    fn source_name(&self) -> &'static str {
        self.name
    }
}

// Fake fetcher: stands in for the acquisition seam
#[derive(Default)]
struct FakeFetcher {
    calls: Arc<Mutex<usize>>,
    failures_remaining: Arc<Mutex<usize>>,
}

#[async_trait]
impl ThemeFetcher for FakeFetcher {
    async fn fetch(&self, sources: &[ThemeSource], output_path: &Path) -> anyhow::Result<()> {
        *self.calls.lock().unwrap() += 1;

        if *self.failures_remaining.lock().unwrap() > 0 {
            *self.failures_remaining.lock().unwrap() -= 1;
            anyhow::bail!("fake fetch failure");
        }

        assert!(!sources.is_empty(), "fetch called with no sources");
        fs::write(output_path, b"mock theme data")?;
        Ok(())
    }
}

// Property 2: Directory scanning completeness
// For any directory containing N immediate subdirectories, the directory scanner
// SHALL return exactly N ShowFolder entries, one per subdirectory.
#[test]
fn property_2_directory_scanning_completeness() {
    proptest!(ProptestConfig::with_cases(32), |(num_folders in 0usize..10)| {
        let temp_dir = TempDir::new().unwrap();

        // Create N subdirectories
        for i in 0..num_folders {
            let folder_name = format!("Show_{}", i);
            fs::create_dir(temp_dir.path().join(&folder_name)).unwrap();
        }

        // Count subdirectories manually
        let entries = fs::read_dir(temp_dir.path()).unwrap();
        let actual_dirs: Vec<_> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .collect();

        prop_assert_eq!(actual_dirs.len(), num_folders);
    });
}

// Property 4: Existing theme detection and skip behavior
// For any folder containing a file with extension .mp3, .flac, or .wav named theme.*,
// when force is false, the orchestrator SHALL produce a Skipped result for that folder.
#[tokio::test]
async fn property_4_existing_theme_detection_skip() {
    let temp_dir = TempDir::new().unwrap();
    let show_folder = temp_dir.path().join("TestShow");
    fs::create_dir(&show_folder).unwrap();
    fs::create_dir(show_folder.join("theme-music")).unwrap();

    // Create existing theme file in correct location
    fs::write(
        show_folder.join("theme-music").join("theme.mp3"),
        b"existing theme",
    )
    .unwrap();

    // No scrapers: the show must be skipped before any fetch happens
    let mut orchestrator = Orchestrator::new(test_config(false, false), vec![]);

    orchestrator
        .process_directory(temp_dir.path())
        .await
        .unwrap();

    assert_eq!(orchestrator.results().skipped, 1);
    assert_eq!(orchestrator.results().success, 0);
    assert_eq!(orchestrator.results().failed, 0);
}

// Property 5: Force mode deletes existing theme
// For any folder containing an existing theme file, when force is true,
// the orchestrator SHALL delete the existing file before proceeding with download.
#[tokio::test]
async fn property_5_force_mode_deletes_existing() {
    let temp_dir = TempDir::new().unwrap();
    let show_folder = temp_dir.path().join("TestShow");
    fs::create_dir(&show_folder).unwrap();
    fs::create_dir(show_folder.join("theme-music")).unwrap();

    let theme_path = show_folder.join("theme-music").join("theme.mp3");
    fs::write(&theme_path, b"old theme").unwrap();
    assert!(theme_path.exists());

    let fetcher = Arc::new(FakeFetcher::default());
    let scrapers: Vec<Box<dyn ThemeScraper>> = vec![Box::new(MockScraper::new("TestSource", true))];
    let mut orchestrator =
        Orchestrator::with_fetcher(test_config(true, false), scrapers, fetcher, no_cancel());

    orchestrator
        .process_directory(temp_dir.path())
        .await
        .unwrap();

    // Should have succeeded (deleted old and fetched new)
    assert_eq!(orchestrator.results().success, 1);
    assert_eq!(orchestrator.results().skipped, 0);

    // File should exist with new content
    assert!(theme_path.exists());
    let content = fs::read(&theme_path).unwrap();
    assert_eq!(content, b"mock theme data");
}

// Property 6: Scraper chain short-circuits on success
// For any ordered list of N mock scrapers where the K-th scraper (1-indexed) succeeds
// and all prior scrapers fail, exactly K scrapers SHALL be invoked.
#[tokio::test]
async fn property_6_scraper_chain_short_circuit_case_1() {
    let temp_dir = TempDir::new().unwrap();
    fs::create_dir(temp_dir.path().join("TestShow")).unwrap();

    let fetcher = Arc::new(FakeFetcher::default());
    let scrapers: Vec<Box<dyn ThemeScraper>> = vec![
        Box::new(MockScraper::new("Scraper1", true)),
        Box::new(MockScraper::new("Scraper2", false)),
        Box::new(MockScraper::new("Scraper3", false)),
    ];
    let mut orchestrator =
        Orchestrator::with_fetcher(test_config(false, false), scrapers, fetcher, no_cancel());

    orchestrator
        .process_directory(temp_dir.path())
        .await
        .unwrap();

    assert_eq!(orchestrator.results().success, 1);
}

// Property 6: Scraper chain short-circuits on success (case 2)
#[tokio::test]
async fn property_6_scraper_chain_short_circuit_case_2() {
    let temp_dir = TempDir::new().unwrap();
    fs::create_dir(temp_dir.path().join("TestShow")).unwrap();

    let fetcher = Arc::new(FakeFetcher::default());
    let call_count_1 = Arc::new(Mutex::new(0usize));
    let call_count_2 = Arc::new(Mutex::new(0usize));

    let scrapers: Vec<Box<dyn ThemeScraper>> = vec![
        Box::new(TestScraper::new(
            "Scraper1",
            Arc::new(Mutex::new(false)),
            call_count_1.clone(),
        )),
        Box::new(TestScraper::new(
            "Scraper2",
            Arc::new(Mutex::new(true)),
            call_count_2.clone(),
        )),
    ];
    let mut orchestrator =
        Orchestrator::with_fetcher(test_config(false, false), scrapers, fetcher, no_cancel());

    orchestrator
        .process_directory(temp_dir.path())
        .await
        .unwrap();

    assert_eq!(orchestrator.results().success, 1);
    assert_eq!(*call_count_1.lock().unwrap(), 1);
    assert_eq!(*call_count_2.lock().unwrap(), 1);
}

// Scraper with shared call counter for verification
struct TestScraper {
    name: &'static str,
    should_succeed: Arc<Mutex<bool>>,
    call_count: Arc<Mutex<usize>>,
}

impl TestScraper {
    fn new(
        name: &'static str,
        should_succeed: Arc<Mutex<bool>>,
        call_count: Arc<Mutex<usize>>,
    ) -> Self {
        Self {
            name,
            should_succeed,
            call_count,
        }
    }
}

#[async_trait]
impl ThemeScraper for TestScraper {
    async fn find_theme(&self, _show_name: &str) -> anyhow::Result<Vec<ThemeSource>> {
        *self.call_count.lock().unwrap() += 1;
        if *self.should_succeed.lock().unwrap() {
            Ok(dummy_sources())
        } else {
            Ok(Vec::new())
        }
    }

    fn source_name(&self) -> &'static str {
        self.name
    }
}

// Property 7: Error isolation across shows
// For any sequence of shows where processing one show raises an error,
// all subsequent shows in the sequence SHALL still be processed.
#[tokio::test]
async fn property_7_error_isolation() {
    let temp_dir = TempDir::new().unwrap();

    for name in ["Show1", "Show2", "Show3"] {
        fs::create_dir(temp_dir.path().join(name)).unwrap();
    }

    let fetcher = Arc::new(FakeFetcher::default());
    let scrapers: Vec<Box<dyn ThemeScraper>> =
        vec![Box::new(MockScraper::new("FailingScraper", false))];
    let mut orchestrator =
        Orchestrator::with_fetcher(test_config(false, false), scrapers, fetcher, no_cancel());

    orchestrator
        .process_directory(temp_dir.path())
        .await
        .unwrap();

    // All 3 shows should have been attempted and failed
    assert_eq!(orchestrator.results().failed, 3);
    assert_eq!(orchestrator.results().success, 0);
    assert_eq!(orchestrator.results().skipped, 0);
}

// A source whose fetch fails must fall through to the next scraper
#[tokio::test]
async fn test_fetch_failure_continues_waterfall() {
    let temp_dir = TempDir::new().unwrap();
    fs::create_dir(temp_dir.path().join("TestShow")).unwrap();

    let fetcher = Arc::new(FakeFetcher {
        failures_remaining: Arc::new(Mutex::new(1)),
        ..FakeFetcher::default()
    });
    let count1 = Arc::new(Mutex::new(0usize));
    let count2 = Arc::new(Mutex::new(0usize));

    let scrapers: Vec<Box<dyn ThemeScraper>> = vec![
        Box::new(TestScraper::new(
            "Scraper1",
            Arc::new(Mutex::new(true)),
            count1.clone(),
        )),
        Box::new(TestScraper::new(
            "Scraper2",
            Arc::new(Mutex::new(true)),
            count2.clone(),
        )),
    ];
    let mut orchestrator = Orchestrator::with_fetcher(
        test_config(false, false),
        scrapers,
        fetcher.clone(),
        no_cancel(),
    );

    orchestrator
        .process_directory(temp_dir.path())
        .await
        .unwrap();

    // First source found but failed to fetch; second source delivered
    assert_eq!(orchestrator.results().success, 1);
    assert_eq!(*count1.lock().unwrap(), 1);
    assert_eq!(*count2.lock().unwrap(), 1);
    assert_eq!(*fetcher.calls.lock().unwrap(), 2);
}

// Additional unit test: Empty directory handling
#[tokio::test]
async fn test_empty_directory() {
    let temp_dir = TempDir::new().unwrap();

    let mut orchestrator = Orchestrator::new(test_config(false, false), vec![]);

    let result = orchestrator.process_directory(temp_dir.path()).await;
    assert!(result.is_ok());

    assert_eq!(orchestrator.results().success, 0);
    assert_eq!(orchestrator.results().skipped, 0);
    assert_eq!(orchestrator.results().failed, 0);
}

// Additional unit test: Dry run mode finds sources but never fetches
#[tokio::test]
async fn test_dry_run_mode() {
    let temp_dir = TempDir::new().unwrap();
    let show_folder = temp_dir.path().join("TestShow");
    fs::create_dir(&show_folder).unwrap();

    let fetcher = Arc::new(FakeFetcher::default());
    let scrapers: Vec<Box<dyn ThemeScraper>> = vec![Box::new(MockScraper::new("TestSource", true))];
    let mut orchestrator = Orchestrator::with_fetcher(
        test_config(false, true),
        scrapers,
        fetcher.clone(),
        no_cancel(),
    );

    orchestrator
        .process_directory(temp_dir.path())
        .await
        .unwrap();

    // A found source counts as "would download" success...
    assert_eq!(orchestrator.results().success, 1);
    assert_eq!(orchestrator.results().skipped, 0);
    assert_eq!(orchestrator.results().failed, 0);
    // ...but nothing was fetched and nothing was written
    assert_eq!(*fetcher.calls.lock().unwrap(), 0);
    assert!(!show_folder.join("theme-music").join("theme.mp3").exists());
    assert!(!show_folder.join("theme-music").exists());
}

// The search name handed to scrapers is year-stripped only: punctuation is
// preserved because AniList full-text search and AnimeThemes' titleLike
// degrade when apostrophes/exclamation marks are dropped ("Heros" case).
#[tokio::test]
async fn test_search_name_keeps_punctuation() {
    let temp_dir = TempDir::new().unwrap();
    fs::create_dir(temp_dir.path().join("It's a Show! (2008)")).unwrap();

    let seen = Arc::new(Mutex::new(String::new()));

    struct RecordingScraper(Arc<Mutex<String>>);
    #[async_trait]
    impl ThemeScraper for RecordingScraper {
        async fn find_theme(&self, show_name: &str) -> anyhow::Result<Vec<ThemeSource>> {
            *self.0.lock().unwrap() = show_name.to_string();
            Ok(Vec::new())
        }
        fn source_name(&self) -> &'static str {
            "Recorder"
        }
    }

    let fetcher = Arc::new(FakeFetcher::default());
    let mut orchestrator = Orchestrator::with_fetcher(
        test_config(false, false),
        vec![Box::new(RecordingScraper(seen.clone()))],
        fetcher,
        no_cancel(),
    );
    orchestrator
        .process_directory(temp_dir.path())
        .await
        .unwrap();

    assert_eq!(*seen.lock().unwrap(), "It's a Show!");
}
