use std::path::Path;
use thiserror::Error;

use crate::config::Config;

/// FFmpeg error categories
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FfmpegErrorType {
    MissingCodec,
    CorruptedInput,
    DiskSpace,
    PermissionDenied,
    Timeout,
    InvalidFormat,
    Unknown,
}

/// FFmpeg error with categorization
#[derive(Error, Debug)]
#[error("FFmpeg {error_type:?}: {message}")]
pub struct FfmpegError {
    pub error_type: FfmpegErrorType,
    pub message: String,
    pub stderr: String,
}

/// Parser for FFmpeg error messages
pub struct FfmpegErrorParser;

impl FfmpegErrorParser {
    /// Categorize FFmpeg error from stderr output
    pub fn categorize_error(stderr: &str) -> FfmpegErrorType {
        let stderr_lower = stderr.to_lowercase();

        // Check for specific error patterns
        if stderr_lower.contains("unknown encoder")
            || stderr_lower.contains("encoder not found")
            || stderr_lower.contains("codec not found")
        {
            return FfmpegErrorType::MissingCodec;
        }

        if stderr_lower.contains("no space left on device") || stderr_lower.contains("disk full") {
            return FfmpegErrorType::DiskSpace;
        }

        if stderr_lower.contains("permission denied") || stderr_lower.contains("access denied") {
            return FfmpegErrorType::PermissionDenied;
        }

        if stderr_lower.contains("invalid data found")
            || stderr_lower.contains("corrupt")
            || stderr_lower.contains("truncated")
            || stderr_lower.contains("header missing")
        {
            return FfmpegErrorType::CorruptedInput;
        }

        if stderr_lower.contains("invalid argument")
            || stderr_lower.contains("unsupported")
            || stderr_lower.contains("unknown format")
        {
            return FfmpegErrorType::InvalidFormat;
        }

        FfmpegErrorType::Unknown
    }
}

/// The ffmpeg argv for an audio conversion, built as a pure value (testable).
#[must_use]
pub fn convert_args(input: &Path, output: &Path, bitrate: &str) -> Vec<String> {
    vec![
        "-i".into(),
        input.display().to_string(),
        "-vn".into(), // No video
        "-acodec".into(),
        Config::AUDIO_CODEC.into(),
        "-b:a".into(),
        bitrate.into(),
        "-y".into(), // Overwrite output file
        output.display().to_string(),
    ]
}

/// Convert audio/video file to MP3 format using FFmpeg
pub async fn convert_audio(input: &Path, output: &Path, bitrate: &str) -> Result<(), FfmpegError> {
    tracing::info!(
        "[FFmpeg] Converting {} to {}",
        input.display(),
        output.display()
    );
    tracing::info!("[FFmpeg] Using bitrate: {}", bitrate);

    let result = crate::subprocess::run_captured(
        "ffmpeg",
        &convert_args(input, output, bitrate),
        Some(Config::FFMPEG_TIMEOUT_SEC),
    )
    .await;

    match result {
        Ok(output_result) => {
            if output_result.status.success() {
                tracing::info!("[FFmpeg] Conversion successful");
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output_result.stderr).to_string();
                let error_type = FfmpegErrorParser::categorize_error(&stderr);
                tracing::error!("[FFmpeg] Conversion failed: {:?}", error_type);
                tracing::error!("[FFmpeg] stderr: {}", stderr);
                Err(FfmpegError {
                    error_type,
                    message: format!(
                        "FFmpeg conversion failed with exit code: {:?}",
                        output_result.status.code()
                    ),
                    stderr,
                })
            }
        }
        Err(crate::subprocess::RunError::Timeout { secs, .. }) => {
            tracing::error!("[FFmpeg] Operation timed out after {} seconds", secs);
            Err(FfmpegError {
                error_type: FfmpegErrorType::Timeout,
                message: format!("FFmpeg operation timed out after {secs} seconds"),
                stderr: String::new(),
            })
        }
        Err(err @ crate::subprocess::RunError::Spawn { .. }) => {
            tracing::error!("[FFmpeg] Failed to execute: {}", err);
            Err(FfmpegError {
                error_type: FfmpegErrorType::Unknown,
                message: err.to_string(),
                stderr: String::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_args_pins_the_flag_sequence() {
        let args = convert_args(Path::new("in.webm"), Path::new("out.mp3"), "320k");
        assert_eq!(
            args,
            vec![
                "-i",
                "in.webm",
                "-vn",
                "-acodec",
                "libmp3lame",
                "-b:a",
                "320k",
                "-y",
                "out.mp3",
            ]
        );
    }

    #[test]
    fn test_categorize_missing_codec() {
        let stderr = "Unknown encoder 'libmp3lame'";
        assert_eq!(
            FfmpegErrorParser::categorize_error(stderr),
            FfmpegErrorType::MissingCodec
        );
    }

    #[test]
    fn test_categorize_disk_space() {
        let stderr = "Error writing output: No space left on device";
        assert_eq!(
            FfmpegErrorParser::categorize_error(stderr),
            FfmpegErrorType::DiskSpace
        );
    }

    #[test]
    fn test_categorize_permission_denied() {
        let stderr = "output.mp3: Permission denied";
        assert_eq!(
            FfmpegErrorParser::categorize_error(stderr),
            FfmpegErrorType::PermissionDenied
        );
    }

    #[test]
    fn test_categorize_corrupted_input() {
        let stderr = "Invalid data found when processing input";
        assert_eq!(
            FfmpegErrorParser::categorize_error(stderr),
            FfmpegErrorType::CorruptedInput
        );
    }

    #[test]
    fn test_categorize_invalid_format() {
        let stderr = "Unknown format detected";
        assert_eq!(
            FfmpegErrorParser::categorize_error(stderr),
            FfmpegErrorType::InvalidFormat
        );
    }

    #[test]
    fn test_categorize_unknown() {
        let stderr = "Some random error message";
        assert_eq!(
            FfmpegErrorParser::categorize_error(stderr),
            FfmpegErrorType::Unknown
        );
    }
}
