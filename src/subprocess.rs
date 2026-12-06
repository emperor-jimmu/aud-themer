use std::process::Output;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

/// Kill a spawned child *and its whole tree* synchronously.
///
/// `kill_on_drop` only kills the direct child — but on Windows the pip-installed
/// `yt-dlp` is a batch shim that spawns a nested `yt-dlp.exe`; killing the head
/// leaves the grandchild running as an orphan that keeps writing its captured
/// output wherever the console points (the JSON dumps) and can stall
/// collection. Task-tree kill on Windows, plain SIGKILL elsewhere (no shim
/// nesting there). Spawns and returns — never blocks, lock-safe to call while
/// other tasks hold process locks.
fn kill_tree(pid: u32) {
    #[cfg(windows)]
    let killed = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok();

    #[cfg(not(windows))]
    let killed = {
        extern "C" {
            fn kill(p: i32, sig: i32) -> i32;
        }
        unsafe { kill(pid as i32, 9) == 0 }
    };

    if !killed {
        tracing::debug!("process tree kill failed for pid {pid}");
    }
}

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
    // Spawn-and-own rather than `output()` so the timeout path can sweep the
    // whole tree (kill_on_drop only takes the direct child; winget yt-dlp
    // nests a bootloader + real process). NOTE: tokio's `wait_with_output`
    // does NOT auto-pipe the way std's does — without explicit `piped()` the
    // child inherits *our* stdout, dumping its JSON on the console and
    // leaving the captured buffer empty (the 1.8.0 regression).
    let child = Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| RunError::Spawn {
            bin: bin.to_string(),
            source,
        })?;
    let pid = child.id();

    let output = match timeout_secs {
        Some(secs) => {
            let result = timeout(Duration::from_secs(secs), child.wait_with_output()).await;
            if result.is_err()
                && let Some(pid) = pid
            {
                // kill_on_drop took the direct child; sweep the whole tree
                // (shim-spawned grandchildren would otherwise orphan).
                kill_tree(pid);
            }
            result.map_err(|_| RunError::Timeout {
                bin: bin.to_string(),
                secs,
            })?
        }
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
