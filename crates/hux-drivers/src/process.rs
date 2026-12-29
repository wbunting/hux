use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use hux_core::{CoreError, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc, watch};

const MAX_STDERR_LINES: usize = 16;
const MAX_STDERR_BYTES: usize = 2048;
const MAX_SUMMARY_CHARS: usize = 400;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(100);

/// Bounded tail of a child process's stderr, shared with the driver so unexpected
/// exits can surface the real error message instead of a bare "stdout closed".
#[derive(Clone, Debug)]
pub struct StderrTail {
    lines: Arc<StdMutex<VecDeque<String>>>,
    eof_rx: watch::Receiver<bool>,
}

impl StderrTail {
    /// Empty, already-closed tail for synthetic/test sessions without a subprocess.
    #[must_use]
    pub fn empty() -> Self {
        let (_tx, rx) = watch::channel(true);
        Self {
            lines: Arc::new(StdMutex::new(VecDeque::new())),
            eof_rx: rx,
        }
    }

    fn push_line(lines: &StdMutex<VecDeque<String>>, line: String) {
        let mut guard = lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push_back(line);
        while guard.len() > MAX_STDERR_LINES {
            guard.pop_front();
        }
        let mut total: usize = guard.iter().map(String::len).sum();
        while total > MAX_STDERR_BYTES && guard.len() > 1 {
            if let Some(removed) = guard.pop_front() {
                total = total.saturating_sub(removed.len());
            }
        }
    }

    /// Return a concise single-line summary of captured stderr lines, if any.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        let guard = self
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_empty() {
            return None;
        }
        let joined = guard.iter().cloned().collect::<Vec<_>>().join(" | ");
        let trimmed = joined.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.chars().count() <= MAX_SUMMARY_CHARS {
            Some(trimmed.to_owned())
        } else {
            let mut out: String = trimmed.chars().take(MAX_SUMMARY_CHARS).collect();
            out.push('…');
            Some(out)
        }
    }

    /// Wait briefly for the stderr reader to reach EOF, then return the captured
    /// stderr summary if non-empty or `fallback` otherwise.
    pub async fn exit_detail(&self, fallback: &str) -> String {
        let mut rx = self.eof_rx.clone();
        if !*rx.borrow() {
            let _ = tokio::time::timeout(STDERR_DRAIN_TIMEOUT, rx.wait_for(|done| *done)).await;
        }
        self.summary().unwrap_or_else(|| fallback.to_owned())
    }
}

/// Spawned CLI child process with line-buffered writer channel and owned `Child` handle.
pub struct SpawnedProcess {
    pub child: Arc<Mutex<Child>>,
    pub stdin_tx: mpsc::UnboundedSender<String>,
    pub stdout: BufReader<ChildStdout>,
    pub stderr: StderrTail,
}

/// Spawn a subprocess with piped stdin/stdout/stderr, `kill_on_drop(true)`,
/// dedicated stdin writer task, and background stderr logger.
///
/// Conflicting `HERDR_*` pane variables are scrubbed from the child environment
/// before applying explicit provider `env` overrides so wrapped CLIs (`pi`,
/// `claude`, `codex`, `opencode`, …) never fight `hux` for the same Herdr pane.
pub fn spawn_line_process(
    provider_name: &str,
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Result<SpawnedProcess> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    hux_core::herdr::scrub_herdr_env(&mut cmd);

    // An inherited API key can silently take precedence over a directory's
    // signed-in user. Remove overrides only on the child, before explicit env.
    if env.contains_key("CLAUDE_CONFIG_DIR") {
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_PROFILE",
            "ANTHROPIC_FEDERATION_RULE_ID",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
        ] {
            cmd.env_remove(key);
        }
    }
    if env.contains_key("CODEX_HOME") {
        cmd.env_remove("OPENAI_API_KEY").env_remove("CODEX_API_KEY");
    }
    for (k, v) in env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|source| CoreError::SpawnFailed {
        command: format!("{program} {}", args.join(" ")),
        source,
    })?;

    let mut stdin = child.stdin.take().ok_or_else(|| CoreError::Protocol {
        provider: provider_name.to_owned(),
        message: "failed to capture child stdin".to_owned(),
    })?;
    let stdout = child.stdout.take().ok_or_else(|| CoreError::Protocol {
        provider: provider_name.to_owned(),
        message: "failed to capture child stdout".to_owned(),
    })?;
    let stderr = child.stderr.take();

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    let writer_provider = provider_name.to_owned();
    tokio::spawn(async move {
        while let Some(mut line) = stdin_rx.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if let Err(err) = stdin.write_all(line.as_bytes()).await {
                tracing::debug!(provider = %writer_provider, %err, "child stdin write failed");
                break;
            }
            if let Err(err) = stdin.flush().await {
                tracing::debug!(provider = %writer_provider, %err, "child stdin flush failed");
                break;
            }
        }
    });

    let stderr_lines = Arc::new(StdMutex::new(VecDeque::new()));
    let (stderr_eof_tx, stderr_eof_rx) = watch::channel(stderr.is_none());
    if let Some(stderr) = stderr {
        let log_provider = provider_name.to_owned();
        let captured = Arc::clone(&stderr_lines);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    tracing::debug!(provider = %log_provider, stderr = %trimmed, "provider stderr");
                    StderrTail::push_line(&captured, trimmed.to_owned());
                }
            }
            let _ = stderr_eof_tx.send(true);
        });
    }

    Ok(SpawnedProcess {
        child: Arc::new(Mutex::new(child)),
        stdin_tx,
        stdout: BufReader::new(stdout),
        stderr: StderrTail {
            lines: stderr_lines,
            eof_rx: stderr_eof_rx,
        },
    })
}

/// Gracefully terminate a spawned child process.
pub async fn shutdown_child(child: &Arc<Mutex<Child>>) -> Result<()> {
    let mut guard = child.lock().await;
    if guard.try_wait()?.is_none() {
        guard.start_kill()?;
        tokio::time::timeout(std::time::Duration::from_secs(2), guard.wait())
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "provider did not exit after kill",
                )
            })??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn scrub_herdr_env_removes_herdr_pane_variables_from_child() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(
                r#"printf 'ENV=%s|SOCK=%s|PANE=%s|TAB=%s|WS=%s|SESS=%s|BIN=%s|KEEP=%s' \
                "$HERDR_ENV" "$HERDR_SOCKET_PATH" "$HERDR_PANE_ID" "$HERDR_TAB_ID" \
                "$HERDR_WORKSPACE_ID" "$HERDR_SESSION" "$HERDR_BIN_PATH" "$HUX_KEEP""#,
            )
            .env("HERDR_ENV", "1")
            .env("HERDR_SOCKET_PATH", "/tmp/herdr.sock")
            .env("HERDR_PANE_ID", "w1:p1")
            .env("HERDR_TAB_ID", "w1:t1")
            .env("HERDR_WORKSPACE_ID", "w1")
            .env("HERDR_SESSION", "default")
            .env("HERDR_BIN_PATH", "/usr/bin/herdr")
            .env("HUX_KEEP", "yes");

        hux_core::herdr::scrub_herdr_env(&mut cmd);

        let output = cmd.output().await.expect("run sh");
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout, "ENV=|SOCK=|PANE=|TAB=|WS=|SESS=|BIN=|KEEP=yes");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_line_process_allows_explicit_provider_env_after_scrub() {
        let mut env = BTreeMap::new();
        env.insert("HUX_EXPLICIT".to_owned(), "ok".to_owned());
        let mut spawned = spawn_line_process(
            "test",
            "sh",
            &[
                "-c".to_owned(),
                r#"echo "ENV=${HERDR_ENV:-unset} EXPLICIT=${HUX_EXPLICIT:-unset}""#.to_owned(),
            ],
            Path::new("/tmp"),
            &env,
        )
        .expect("spawn sh");

        let mut line = String::new();
        spawned
            .stdout
            .read_line(&mut line)
            .await
            .expect("read line");
        assert_eq!(line.trim(), "ENV=unset EXPLICIT=ok");
        shutdown_child(&spawned.child).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_line_process_captures_stderr_on_quick_exit() {
        let mut spawned = spawn_line_process(
            "pi",
            "sh",
            &[
                "-c".to_owned(),
                r#"echo 'Error: Model "ai-router:claude-opus-5-5" not found.' >&2; exit 1"#
                    .to_owned(),
            ],
            Path::new("/tmp"),
            &BTreeMap::new(),
        )
        .expect("spawn sh");

        let mut line = String::new();
        let n = spawned.stdout.read_line(&mut line).await.expect("read eof");
        assert_eq!(n, 0);

        let detail = spawned.stderr.exit_detail("stdout closed").await;
        assert!(
            detail.contains("Model \"ai-router:claude-opus-5-5\" not found"),
            "expected stderr in exit_detail, got: {detail}"
        );
    }
}
