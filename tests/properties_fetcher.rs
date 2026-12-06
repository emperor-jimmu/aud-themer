// Tests for the theme fetcher seam (ADR-0001).
// The real ThemePipeline is exercised through its interface against a local
// TCP responder — no external network, no new dev-dependency.

use audio_theme_downloader::fetcher::{ThemeFetcher, ThemePipeline};
use audio_theme_downloader::scrapers::ThemeSource;
use std::net::SocketAddr;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serves one canned HTTP response per connection; returns its base URL.
async fn serve(status_line: &str, content_type: &str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();

    let status_line = status_line.to_string();
    let content_type = content_type.to_string();

    // Keep the listener alive for the whole test via a spawned loop that
    // answers as many connections as the fetcher opens.
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let status_line = status_line.clone();
            let content_type = content_type.clone();
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.flush().await;
            });
        }
    });

    format!("http://{addr}")
}

fn http_source(url: &str) -> ThemeSource {
    ThemeSource::Http {
        url: url.to_string(),
        referer: None,
    }
}

fn pipeline() -> Arc<ThemePipeline> {
    Arc::new(ThemePipeline::new(None))
}

fn junk_bytes(len: usize) -> Vec<u8> {
    vec![0xABu8; len]
}

// Streaming a large audio/mpeg body lands as the final file via rename,
// with no temp file left behind.
#[tokio::test]
async fn fetch_streams_direct_mp3_and_validates() {
    let body = junk_bytes(600_000);
    let base = serve("200 OK", "audio/mpeg", body.clone()).await;
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("theme.mp3");

    pipeline()
        .fetch(&[http_source(&base)], &out)
        .await
        .expect("fetch should succeed");

    assert_eq!(std::fs::read(&out).unwrap(), body);
    assert!(!dir.path().join("theme.tmp").exists());
}

// The 500 KB size guard fires: a tiny download fails and leaves nothing behind.
#[tokio::test]
async fn fetch_rejects_undersized_file() {
    let base = serve("200 OK", "audio/mpeg", junk_bytes(10)).await;
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("theme.mp3");

    let result = pipeline().fetch(&[http_source(&base)], &out).await;

    assert!(result.is_err(), "10-byte theme must fail validation");
    assert!(!out.exists(), "rejected download must be cleaned up");
    assert!(!dir.path().join("theme.tmp").exists());
}

// A declared body over the 20 MB cap (whole-movie rip) is refused from the
// header, before anything is written to disk.
#[tokio::test]
async fn fetch_rejects_oversized_declared_media() {
    let base = serve(
        "200 OK",
        "audio/mpeg",
        junk_bytes(audio_theme_downloader::config::Config::MAX_THEME_FILE_BYTES as usize + 1),
    )
    .await;
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("theme.mp3");

    let result = pipeline().fetch(&[http_source(&base)], &out).await;

    let err = result.expect_err("100 MB+ media must be refused");
    assert!(format!("{err:#}").contains("too large"), "{err:#}");
    assert!(!out.exists());
    assert!(!dir.path().join("theme.tmp").exists());
}

// A non-200 status fails the source without creating any file.
#[tokio::test]
async fn fetch_fails_on_http_error() {
    let base = serve("404 Not Found", "text/html", b"nope".to_vec()).await;
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("theme.mp3");

    assert!(pipeline().fetch(&[http_source(&base)], &out).await.is_err());
    assert!(!out.exists());
}

// Sources are tried in priority order: an unreachable first source falls
// through to a working second one.
#[tokio::test]
async fn fetch_tries_sources_in_order() {
    let body = junk_bytes(600_000);
    let base = serve("200 OK", "audio/mpeg", body).await;
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("theme.mp3");

    let dead = http_source("http://127.0.0.1:1/unreachable");
    let alive = http_source(&base);

    pipeline()
        .fetch(&[dead, alive], &out)
        .await
        .expect("second source should deliver");
    assert!(out.exists());
}

// No sources means nothing to fetch.
#[tokio::test]
async fn fetch_with_no_sources_fails() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("theme.mp3");
    assert!(pipeline().fetch(&[], &out).await.is_err());
}

// A video/webm body takes the conversion branch; junk bytes are never a
// valid webm, so the fetch must fail either way (ffmpeg missing -> spawn
// error, ffmpeg present -> decode error) and leave no files behind. This
// keeps the test CI-safe: the test job installs neither ffmpeg nor yt-dlp.
#[tokio::test]
async fn webm_body_takes_conversion_branch_and_cleans_up() {
    let base = serve("200 OK", "video/webm", junk_bytes(600_000)).await;
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("theme.mp3");

    let result = pipeline().fetch(&[http_source(&base)], &out).await;

    assert!(result.is_err(), "junk webm must not convert successfully");
    assert!(!out.exists());
    assert!(!dir.path().join("theme.tmp").exists());
}

// A referer on the source is sent as the hotlink-guard header pair.
#[tokio::test]
async fn fetch_sends_referer_headers() {
    // Responder captures the request line and headers, then errors out.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(String::new()));

    let captured_clone = captured.clone();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 2048];
        let n = socket.read(&mut buf).await.unwrap_or(0);
        *captured_clone.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
        let _ = socket
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    });

    let dir = TempDir::new().unwrap();
    let source = ThemeSource::Http {
        url: format!("http://{addr}/media"),
        referer: Some("https://animethemes.moe/"),
    };

    let _ = pipeline()
        .fetch(&[source], &dir.path().join("theme.mp3"))
        .await;

    let request = captured.lock().unwrap().to_lowercase();
    assert!(
        request.contains("referer: https://animethemes.moe/"),
        "request missing Referer: {request}"
    );
    assert!(
        request.contains("origin: https://animethemes.moe"),
        "request missing Origin: {request}"
    );
    assert!(request.contains("user-agent: audio-theme-downloader/"));
}
