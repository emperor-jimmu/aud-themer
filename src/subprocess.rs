use std::process::Output;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

/// Failures that happen before a process produces an exit status.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("{bin} timed out after {secs}s")]
    Timeout { bin: String, secs: u64 },
    #[error("Failed to execute {bin}: {source}")]
    Spawn {
        bin: String,
        #[source]
        source: std::io::Error,
    },
}

/// The single place external tool processes are started.
///
/// Callers build `args` as pure values (so command construction stays testable)
/// and classify non-zero exit statuses from the returned `Output` themselves.
///
/// # Errors
///
/// Returns [`RunError`] if the process cannot be spawned or exceeds `timeout_secs`.
pub async fn run_captured(
    bin: &str,
    args: &[String],
    timeout_secs: Option<u64>,
) -> Result<Output, RunError> {
    // Spawn-and-own rather than awaiting `output()`: a cancelled output()
    // future abandons the child, which keeps running (and holding pipes)
    // to its natural end. `kill_on_drop` makes the timeout's cancellation
    // actually terminate and reap the process.
    let child = Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| RunError::Spawn {
            bin: bin.to_string(),
            source,
        })?;

    let output = match timeout_secs {
        Some(secs) => timeout(Duration::from_secs(secs), child.wait_with_output())
            .await
            .map_err(|_| RunError::Timeout {
                bin: bin.to_string(),
                secs,
            })?,
        None => child.wait_with_output().await,
    }
    .map_err(|source| RunError::Spawn {
        bin: bin.to_string(),
        source,
    })?;

    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_captured_process_and_exposes_status() {
        let checker = if cfg!(windows) { "cmd" } else { "/bin/sh" };
        let args: Vec<String> = if cfg!(windows) {
            vec!["/C".into(), "exit 3".into()]
        } else {
            vec!["-c".into(), "exit 3".into()]
        };
        let output = run_captured(checker, &args, Some(10)).await.unwrap();
        assert!(!output.status.success());
        assert_eq!(output.status.code(), Some(3));
    }

    #[tokio::test]
    async fn missing_binary_is_a_spawn_error() {
        let result = run_captured("definitely-not-a-real-binary-xyz", &[], Some(5)).await;
        assert!(matches!(result, Err(RunError::Spawn { .. })));
    }

    #[tokio::test]
    async fn timeout_fires() {
        let sleeper = if cfg!(windows) { "ping" } else { "sleep" };
        let args: Vec<String> = if cfg!(windows) {
            vec!["-n".into(), "30".into(), "127.0.0.1".into()]
        } else {
            vec!["30".into()]
        };
        let result = run_captured(sleeper, &args, Some(1)).await;
        assert!(matches!(result, Err(RunError::Timeout { secs: 1, .. })));
    }
}
