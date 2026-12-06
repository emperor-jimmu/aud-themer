use anyhow::Result;
use regex::Regex;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

static TRAILING_META_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\s*\(\d{4}\)|\s*\{[^}]+\})+\s*$")
        .expect("Failed to compile trailing-metadata regex")
});

/// Sanitize a filename by removing or replacing invalid characters
#[must_use]
pub fn sanitize_filename(filename: &str) -> String {
    filename
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Validate that a file meets the minimum size requirement
#[must_use]
pub fn validate_file_size(path: &Path, min_size: u64) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.len() >= min_size)
}

/// Get formatted file size string (e.g., "1.5 MB")
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn get_file_size_formatted(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(metadata) => {
            let size = metadata.len();
            if size < 1024 {
                format!("{size} B")
            } else if size < 1024 * 1024 {
                format!("{:.1} KB", size as f64 / 1024.0)
            } else if size < 1024 * 1024 * 1024 {
                format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
            } else {
                format!("{:.1} GB", size as f64 / (1024.0 * 1024.0 * 1024.0))
            }
        }
        Err(_) => "Unknown".to_string(),
    }
}

/// Sanitize input for subprocess calls by removing dangerous characters
///
/// # Errors
///
/// Returns an error if the input exceeds the maximum length or contains path traversal sequences.
pub fn sanitize_for_subprocess(value: &str, max_length: usize) -> Result<String> {
    // Check length
    if value.len() > max_length {
        anyhow::bail!("Input exceeds maximum length of {max_length} characters");
    }

    // Remove shell metacharacters and control characters
    let sanitized = value
        .chars()
        .filter(|c| {
            !matches!(
                c,
                ';' | '|' | '&' | '`' | '<' | '>' | '$' | '\n' | '\r' | '\0'
            ) && !c.is_control()
        })
        .collect::<String>();

    // Check for path traversal
    if sanitized.contains("..") {
        anyhow::bail!("Input contains path traversal sequence");
    }

    Ok(sanitized)
}

/// Validate a show name for safety and length
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn validate_show_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 200 {
        return false;
    }

    // Check for excessive special characters (more than 50% of the string)
    let special_char_count = name
        .chars()
        .filter(|c| !c.is_alphanumeric() && !c.is_whitespace())
        .count();
    let ratio = special_char_count as f64 / name.len() as f64;

    if ratio > 0.5 {
        return false;
    }

    true
}

/// Validate an output path exists and is a directory
///
/// # Errors
///
/// Returns an error if the path does not exist or is not a directory.
pub fn validate_output_path(path: &Path) -> Result<()> {
    if !path.exists() {
        anyhow::bail!("Path does not exist: {}", path.display());
    }

    if !path.is_dir() {
        anyhow::bail!("Path is not a directory: {}", path.display());
    }

    Ok(())
}

/// Pure: the release year from a trailing "(YYYY)" tag (optionally followed
/// by a "{tvdb-...}" id), for disambiguating generic show names at sources
/// that benefit (YouTube).
#[must_use]
pub fn extract_year_tag(name: &str) -> Option<String> {
    static YEAR_TAG_REGEX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\(((?:19|20)\d{2})\)(?:\s*\{[^}]*\})?\s*$").expect("valid year tag regex")
    });
    YEAR_TAG_REGEX
        .captures(name)
        .map(|caps| caps[1].to_string())
}

/// Strip trailing year and id-tag suffixes from a show name
/// (e.g., "The Simpsons (1989)" -> "The Simpsons",
/// "91 Days (2016) {tvdb-309530}" -> "91 Days")
#[must_use]
pub fn strip_year_from_show_name(name: &str) -> String {
    // Match trailing "(YYYY)" and/or "{tvdb-...}" style tags
    TRAILING_META_REGEX.replace(name, "").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("normal_file.mp3"), "normal_file.mp3");
        assert_eq!(
            sanitize_filename("file/with\\slashes.mp3"),
            "file_with_slashes.mp3"
        );
        assert_eq!(
            sanitize_filename("file:with*special?.mp3"),
            "file_with_special_.mp3"
        );
        assert_eq!(
            sanitize_filename("file<with>pipes|.mp3"),
            "file_with_pipes_.mp3"
        );
    }

    #[test]
    fn test_validate_file_size() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.txt");

        // Create a file with 1000 bytes
        let mut file = File::create(&file_path).unwrap();
        file.write_all(&vec![0u8; 1000]).unwrap();

        assert!(validate_file_size(&file_path, 500));
        assert!(validate_file_size(&file_path, 1000));
        assert!(!validate_file_size(&file_path, 1001));
    }

    #[test]
    fn test_get_file_size_formatted() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.txt");

        let mut file = File::create(&file_path).unwrap();
        file.write_all(&vec![0u8; 1024 * 1024 + 512 * 1024])
            .unwrap(); // 1.5 MB

        let size_str = get_file_size_formatted(&file_path);
        assert!(size_str.contains("MB"));
    }

    #[test]
    fn test_sanitize_for_subprocess() {
        assert_eq!(
            sanitize_for_subprocess("normal text", 100).unwrap(),
            "normal text"
        );
        assert_eq!(
            sanitize_for_subprocess("text;with|shell&chars", 100).unwrap(),
            "textwithshellchars"
        );
        assert!(sanitize_for_subprocess("text with ..", 100).is_err());
        assert!(sanitize_for_subprocess(&"a".repeat(201), 200).is_err());
    }

    #[test]
    fn test_validate_show_name() {
        assert!(validate_show_name("The Simpsons"));
        assert!(validate_show_name("Breaking Bad (2008)"));
        assert!(!validate_show_name(""));
        assert!(!validate_show_name(&"a".repeat(201)));
        assert!(!validate_show_name("!!!###$$$%%%^^^&&&***"));
    }

    #[test]
    fn test_extract_year_tag() {
        assert_eq!(
            extract_year_tag("Ironheart (2025)").as_deref(),
            Some("2025")
        );
        assert_eq!(
            extract_year_tag("91 Days (2016) {tvdb-309530}").as_deref(),
            Some("2016")
        );
        assert_eq!(extract_year_tag("The Simpsons"), None);
        // A year mid-name is part of the title, not a tag.
        assert_eq!(extract_year_tag("2012 (2009) Movie"), None);
        assert_eq!(extract_year_tag("Show (1899)"), None);
    }

    #[test]
    fn test_strip_year_from_show_name() {
        assert_eq!(
            strip_year_from_show_name("The Simpsons (1989)"),
            "The Simpsons"
        );
        assert_eq!(
            strip_year_from_show_name("Breaking Bad (2008)"),
            "Breaking Bad"
        );
        assert_eq!(strip_year_from_show_name("The Simpsons"), "The Simpsons");
        assert_eq!(
            strip_year_from_show_name("Show (2020) Extra"),
            "Show (2020) Extra"
        );
        assert_eq!(strip_year_from_show_name("Show (1999)  "), "Show");
        assert_eq!(
            strip_year_from_show_name("91 Days (2016) {tvdb-309530}"),
            "91 Days"
        );
        assert_eq!(strip_year_from_show_name("Show {tvdb-123}"), "Show");
        assert_eq!(
            strip_year_from_show_name("Show (2020) Extra {tvdb-1}"),
            "Show (2020) Extra"
        );
    }
}
