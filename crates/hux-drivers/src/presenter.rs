//! One-shot calls to the conversation presenter: a small model that decides what to tell the
//! user about work the main agent is doing. See `docs/conversation-mode.md`.
//!
//! The presenter runs in a throwaway session with no tools, no project context and its own
//! system prompt. It only sees what [`brief::Brief`] puts in the prompt.

pub mod brief;

use std::sync::Arc;
use std::time::Duration;

use hux_core::{
    ApprovalDecision, ApprovalMode, Config, DriverFactory, DriverKind, DriverSession,
    ProviderTarget, RuntimeEvent, SessionStartOptions, StopReason, ThinkingLevel,
};
use tokio::sync::{mpsc, oneshot};

use brief::Brief;

/// Longest reply worth reading; a presenter that writes more has lost the plot.
const MAX_REPLY_BYTES: usize = 16 * 1024;

/// Ask the presenter for one reply to `brief`.
///
/// Fails (never panics or hangs) on a start error, model error, tool attempt or `timeout`.
/// Dropping or firing `cancel` stops the call. The child process is closed in every case.
pub async fn ask(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    target: &ProviderTarget,
    brief: &Brief,
    timeout: Duration,
    cancel: oneshot::Receiver<()>,
) -> Result<String, String> {
    let mut provider = config
        .provider(&target.provider)
        .map_err(|e| e.to_string())?
        .clone();
    let isolation: &[&str] = match provider.driver {
        DriverKind::PiRpc => &["--no-context-files", "--no-mcp"],
        DriverKind::ClaudeStreamJson => &["--strict-mcp-config"],
        _ => return Err("presenter provider cannot run without tools".to_owned()),
    };
    provider.command.extend(isolation.iter().map(|&f| f.to_owned()));
    provider
        .command
        .extend(["--system-prompt".to_owned(), brief.system().to_owned()]);

    // A neutral directory: the presenter has no business in the project.
    let mut opts = SessionStartOptions::new(
        target.provider.clone(),
        std::env::temp_dir(),
        ApprovalMode::Plan,
        target.model.clone(),
        None,
    );
    opts.thinking_level = Some(
        target
            .thinking_level()
            .ok()
            .flatten()
            .unwrap_or(ThinkingLevel::Off),
    );
    opts.ephemeral = true;
    opts.require_model = target.model.is_some();

    let deadline = tokio::time::Instant::now() + timeout;
    // Not raced against `cancel`: a half-started child must be closed, not abandoned.
    let (driver, mut events) =
        tokio::time::timeout_at(deadline, factory.start(&target.provider, &provider, opts))
            .await
            .map_err(|_| "presenter start timed out".to_owned())?
            .map_err(|e| format!("presenter start failed: {e}"))?;
    let reply = tokio::select! {
        biased;
        _ = cancel => Err("cancelled".to_owned()),
        r = tokio::time::timeout_at(deadline, collect(&*driver, &mut events, &brief.prompt)) => {
            r.unwrap_or_else(|_| Err("presenter timed out".to_owned()))
        }
    };
    let _ = driver.close().await;
    reply
}

async fn collect(
    driver: &dyn DriverSession,
    events: &mut mpsc::UnboundedReceiver<RuntimeEvent>,
    prompt: &str,
) -> Result<String, String> {
    driver
        .send_prompt(prompt)
        .await
        .map_err(|e| format!("presenter prompt failed: {e}"))?;
    let mut reply = String::new();
    let mut last_error = None;
    while let Some(event) = events.recv().await {
        match event {
            RuntimeEvent::TextDelta { text } => {
                reply.push_str(&text);
                if reply.len() > MAX_REPLY_BYTES {
                    return Err("presenter reply too long".to_owned());
                }
            }
            RuntimeEvent::ToolCall { .. } => return Err("presenter tried to use a tool".to_owned()),
            RuntimeEvent::ApprovalRequested(req) => {
                let deny = ApprovalDecision::Deny {
                    option_id: None,
                    reason: None,
                };
                let _ = driver.respond_approval(&req.request_id, deny).await;
                return Err("presenter asked for an approval".to_owned());
            }
            RuntimeEvent::Error { message, fatal } => {
                if fatal {
                    return Err(message);
                }
                last_error = Some(message);
            }
            // Partial output after an error or a cut-off is never shown.
            RuntimeEvent::TurnCompleted { stop_reason, .. } => {
                return match stop_reason {
                    StopReason::EndTurn if !reply.trim().is_empty() => Ok(reply),
                    reason => Err(last_error
                        .unwrap_or_else(|| format!("presenter ended with {reason:?}"))),
                };
            }
            _ => {}
        }
    }
    Err("presenter exited".to_owned())
}
