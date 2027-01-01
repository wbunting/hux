use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use hux_core::{
    ApprovalDecision, ApprovalMode, ApprovalOption, ApprovalOptionKind, ApprovalRequest, CoreError,
    DriverCapabilities, DriverSession, ImageAttachment, ModelInfo, ProviderConfig,
    ProviderDriver, RateLimitInfo, Result, RuntimeEvent, SessionStartOptions, StopReason,
    ThinkingLevel, ToolCallStatus, UsageStats,
};
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::process::Child;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};

use crate::process::{StderrTail, shutdown_child, spawn_line_process};

const CLAUDE_CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

type ClaudePendingControlMap =
    Arc<Mutex<HashMap<String, oneshot::Sender<std::result::Result<Value, String>>>>>;

/// Native Anthropic Claude Code bidirectional `stream-json` driver.
#[derive(Debug, Default)]
pub struct ClaudeDriver;

pub struct ClaudeSession {
    provider_name: String,
    approval_mode: Arc<RwLock<ApprovalMode>>,
    session_id: Arc<RwLock<Option<String>>>,
    current_model: Arc<RwLock<Option<String>>>,
    thinking_level: Arc<RwLock<Option<ThinkingLevel>>>,
    available_models: Arc<RwLock<Vec<ModelInfo>>>,
    next_control_id: AtomicU64,
    stdin_tx: mpsc::UnboundedSender<String>,
    pending_control: ClaudePendingControlMap,
    pending_tool_inputs: Arc<Mutex<HashMap<String, Value>>>,
    child: Arc<Mutex<Child>>,
    stderr: StderrTail,
    mcp_config_path: Option<PathBuf>,
}

impl ClaudeSession {
    async fn process_exited(&self, fallback: &str) -> CoreError {
        CoreError::ProcessExited {
            provider: self.provider_name.clone(),
            detail: self.stderr.exit_detail(fallback).await,
        }
    }

    async fn control_request(&self, request: Value) -> Result<Value> {
        let request_id = format!(
            "ctrl-{}",
            self.next_control_id.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = oneshot::channel();
        self.pending_control
            .lock()
            .await
            .insert(request_id.clone(), tx);

        let payload = json!({
            "type": "control_request",
            "request_id": request_id,
            "request": request,
        });
        if self.stdin_tx.send(payload.to_string()).is_err() {
            self.pending_control.lock().await.remove(&request_id);
            return Err(self.process_exited("stdin channel closed").await);
        }

        match tokio::time::timeout(CLAUDE_CONTROL_TIMEOUT, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(message))) => Err(CoreError::Protocol {
                provider: self.provider_name.clone(),
                message,
            }),
            Ok(Err(_)) => Err(self
                .process_exited("claude exited before responding to control_request")
                .await),
            Err(_) => {
                self.pending_control.lock().await.remove(&request_id);
                Err(CoreError::Protocol {
                    provider: self.provider_name.clone(),
                    message: "timed out waiting for claude control_response".to_owned(),
                })
            }
        }
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        if let Some(ref p) = self.mcp_config_path {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[async_trait]
impl ProviderDriver for ClaudeDriver {
    async fn start_session(
        &self,
        provider_cfg: &ProviderConfig,
        opts: SessionStartOptions,
    ) -> Result<(
        Arc<dyn DriverSession>,
        mpsc::UnboundedReceiver<RuntimeEvent>,
    )> {
        let program = provider_cfg
            .command
            .first()
            .ok_or_else(|| CoreError::Config("Claude provider command is empty".to_owned()))?;
        let mut args = provider_cfg.command[1..].to_vec();

        ensure_flag(&mut args, "-p");
        ensure_flag_val(&mut args, "--input-format", "stream-json");
        ensure_flag_val(&mut args, "--output-format", "stream-json");
        ensure_flag(&mut args, "--verbose");
        ensure_flag(&mut args, "--include-partial-messages");

        ensure_flag_val(
            &mut args,
            "--permission-mode",
            claude_permission_mode(opts.approval),
        );
        // Permit an explicit live switch to bypassPermissions; this flag alone does not enable it.
        ensure_flag(&mut args, "--allow-dangerously-skip-permissions");

        if opts.ephemeral {
            ensure_flag(&mut args, "--no-session-persistence");
            ensure_flag_val(&mut args, "--tools", "");
        }
        if let Some(ref model) = opts.model {
            ensure_flag_val(&mut args, "--model", model);
        }
        if let Some(level) = opts.thinking_level
            && let Some(effort) = claude_effort_for_thinking(level)
        {
            ensure_flag_val(&mut args, "--effort", effort);
        }
        if let Some(ref resume_id) = opts.resume_native_id {
            ensure_flag_val(&mut args, "--resume", resume_id);
        }
        if let Some(ref sys_ctx) = opts.system_context
            && !sys_ctx.trim().is_empty()
        {
            args.push("--append-system-prompt".to_owned());
            args.push(sys_ctx.clone());
        }
        let mcp_config_path = if opts.mcp_servers.is_empty() && opts.http_mcp_servers.is_empty() {
            None
        } else {
            let path = write_claude_mcp_config(&opts)?;
            args.push("--mcp-config".to_owned());
            args.push(path.to_string_lossy().into_owned());
            Some(path)
        };

        let spawned = spawn_line_process(
            &opts.provider_name,
            program,
            &args,
            &opts.cwd,
            &provider_cfg.env,
        )?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let session_id = Arc::new(RwLock::new(opts.resume_native_id.clone()));
        let current_model = Arc::new(RwLock::new(opts.model.clone()));
        let available_models = Arc::new(RwLock::new(Vec::new()));
        let pending_control: ClaudePendingControlMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_tool_inputs: Arc<Mutex<HashMap<String, Value>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let reader_sid = Arc::clone(&session_id);
        let reader_model = Arc::clone(&current_model);
        let reader_control = Arc::clone(&pending_control);
        let reader_inputs = Arc::clone(&pending_tool_inputs);
        let reader_stdin = spawned.stdin_tx.clone();
        let reader_events = events_tx.clone();
        let interactive = opts.emit_unsolicited_events;
        let reader_provider = opts.provider_name.clone();
        let approval_mode = Arc::new(RwLock::new(opts.approval));
        let reader_approval = Arc::clone(&approval_mode);

        tokio::spawn(async move {
            let mut lines = spawned.stdout.lines();
            let mut streamed = HashMap::<u64, String>::new();
            let mut retrying = false;
            let mut monitors = HashMap::new();

            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                if let Some(sid) = msg.get("session_id").and_then(Value::as_str) {
                    *reader_sid.write().await = Some(sid.to_owned());
                }

                let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or_default();
                if retrying && matches!(msg_type, "stream_event" | "assistant" | "result") {
                    retrying = false;
                    let _ = reader_events.send(RuntimeEvent::UiStatus {
                        key: "claude-retry".into(),
                        text: None,
                    });
                }
                match msg_type {
                    "system" => {
                        let subtype = msg.get("subtype").and_then(Value::as_str);
                        if interactive && let Some(active) = update_monitors(&mut monitors, &msg) {
                            let _ = reader_events.send(RuntimeEvent::UiStatus {
                                key: "claude-monitor".into(),
                                text: active.then(|| "◉ Monitoring".into()),
                            });
                        }
                        if subtype == Some("api_retry") {
                            retrying = true;
                            let _ = reader_events.send(RuntimeEvent::UiStatus {
                                key: "claude-retry".into(),
                                text: Some(format!(
                                    "Claude retry {}/{}",
                                    msg["attempt"], msg["max_retries"]
                                )),
                            });
                        } else if matches!(
                            subtype,
                            Some("model_refusal_fallback" | "model_refusal_no_fallback")
                        ) {
                            let message = msg["api_refusal_explanation"]
                                .as_str()
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| msg["content"].as_str())
                                .unwrap_or(if subtype == Some("model_refusal_fallback") {
                                    "Claude switched models after a refusal."
                                } else {
                                    "Claude refused the request; no fallback available."
                                });
                            let _ = reader_events.send(RuntimeEvent::Notice {
                                level: "warning".into(),
                                message: message.to_owned(),
                            });
                        } else if subtype == Some("init") {
                            let model = msg.get("model").and_then(Value::as_str).map(str::to_owned);
                            if model.is_some() {
                                *reader_model.write().await = model.clone();
                            }
                            let _ = reader_events.send(RuntimeEvent::SessionStarted {
                                provider: reader_provider.clone(),
                                native_session_id: reader_sid.read().await.clone(),
                                model,
                            });
                        } else if matches!(subtype, Some("session_title" | "custom_title"))
                            && let Some(title) = msg
                                .get("title")
                                .or_else(|| msg.get("customTitle"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        {
                            let _ = reader_events.send(RuntimeEvent::SessionTitle {
                                title: title.to_owned(),
                            });
                        }
                    }
                    "custom-title" | "summary" => {
                        if let Some(title) = msg
                            .get("customTitle")
                            .or_else(|| msg.get("summary"))
                            .or_else(|| msg.get("title"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let _ = reader_events.send(RuntimeEvent::SessionTitle {
                                title: title.to_owned(),
                            });
                        }
                    }
                    "stream_event" => {
                        if msg["event"]["type"] == "message_start" {
                            streamed.clear();
                        }
                        if let Some(evt) = msg.get("event")
                            && evt.get("type").and_then(Value::as_str)
                                == Some("content_block_delta")
                            && let Some(delta) = evt.get("delta")
                        {
                            match delta.get("type").and_then(Value::as_str) {
                                Some("text_delta") => {
                                    if let Some(text) = delta.get("text").and_then(Value::as_str)
                                        && !text.is_empty()
                                    {
                                        streamed
                                            .entry(evt["index"].as_u64().unwrap_or(0))
                                            .or_default()
                                            .push_str(text);
                                        let _ = reader_events.send(RuntimeEvent::TextDelta {
                                            text: text.to_owned(),
                                        });
                                    }
                                }
                                Some("thinking_delta") => {
                                    if let Some(text) =
                                        delta.get("thinking").and_then(Value::as_str)
                                        && !text.is_empty()
                                    {
                                        let _ = reader_events.send(RuntimeEvent::ThinkingDelta {
                                            text: text.to_owned(),
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "assistant" => {
                        if let Some(blocks) =
                            msg.pointer("/message/content").and_then(Value::as_array)
                        {
                            for (index, block) in blocks.iter().enumerate() {
                                match block.get("type").and_then(Value::as_str) {
                                    Some("text") => {
                                        if let Some(text) = block["text"].as_str().map(|s| {
                                            snapshot_suffix(&mut streamed, index as u64, s)
                                        }) && !text.is_empty()
                                        {
                                            let _ = reader_events.send(RuntimeEvent::TextDelta {
                                                text: text.to_owned(),
                                            });
                                        }
                                    }
                                    Some("tool_use") => {
                                        let id = block
                                            .get("id")
                                            .and_then(Value::as_str)
                                            .unwrap_or("tool")
                                            .to_owned();
                                        let name = block
                                            .get("name")
                                            .and_then(Value::as_str)
                                            .unwrap_or("tool")
                                            .to_owned();
                                        let _ = reader_events.send(RuntimeEvent::ToolCall {
                                            id,
                                            title: name.clone(),
                                            kind: Some(name),
                                            status: ToolCallStatus::InProgress,
                                            input: block.get("input").cloned(),
                                            output: None,
                                            images: Vec::new(),
                                        });
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "user" => {
                        if let Some(blocks) =
                            msg.pointer("/message/content").and_then(Value::as_array)
                        {
                            for block in blocks {
                                if block.get("type").and_then(Value::as_str) == Some("tool_result")
                                {
                                    let id = block
                                        .get("tool_use_id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool")
                                        .to_owned();
                                    let is_err = block
                                        .get("is_error")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    let (output, images) = block
                                        .get("content")
                                        .map_or((None, Vec::new()), extract_claude_tool_result);
                                    let _ = reader_events.send(RuntimeEvent::ToolCall {
                                        id,
                                        title: "tool_result".to_owned(),
                                        kind: None,
                                        status: if is_err {
                                            ToolCallStatus::Failed
                                        } else {
                                            ToolCallStatus::Completed
                                        },
                                        input: None,
                                        output,
                                        images,
                                    });
                                }
                            }
                        }
                    }
                    "rate_limit_event" => {
                        if let Some(info) = msg.get("rate_limit_info") {
                            let status = info
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            let limit_type = info
                                .get("rateLimitType")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let resets_at = info.get("resetsAt").and_then(Value::as_i64);
                            let overage_allowed = matches!(
                                info.get("overageStatus").and_then(Value::as_str),
                                Some("allowed" | "allowed_warning")
                            ) || info["isUsingOverage"] == true
                                || info["overageInUse"] == true;
                            let message = info
                                .get("overageDisabledReason")
                                .filter(|_| status == "rejected" && !overage_allowed)
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let _ = reader_events.send(RuntimeEvent::RateLimit(RateLimitInfo {
                                overage_allowed,
                                status,
                                limit_type,
                                resets_at,
                                message,
                            }));
                        }
                    }
                    "control_request" => {
                        handle_claude_control_request(
                            *reader_approval.read().await,
                            &msg,
                            &reader_stdin,
                            &reader_inputs,
                            &reader_events,
                        )
                        .await;
                    }
                    "control_response" => {
                        if let Some(resp) = msg.get("response")
                            && let Some(req_id) = resp.get("request_id").and_then(Value::as_str)
                            && let Some(tx) = reader_control.lock().await.remove(req_id)
                        {
                            if resp.get("subtype").and_then(Value::as_str) == Some("success") {
                                let _ =
                                    tx.send(Ok(resp.get("response").cloned().unwrap_or(Value::Null)));
                            } else {
                                let err_msg = resp
                                    .get("error")
                                    .or_else(|| resp.get("message"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("Claude control request failed")
                                    .to_owned();
                                let _ = tx.send(Err(err_msg));
                            }
                        }
                    }
                    "result" => {
                        streamed.clear();
                        let is_error = msg
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let context_window = msg
                            .get("modelUsage")
                            .and_then(Value::as_object)
                            .and_then(|map| {
                                map.values()
                                    .find_map(|v| v.get("contextWindow").and_then(Value::as_u64))
                            });
                        let usage = msg.get("usage").map(|u| {
                            let input_t = u.get("input_tokens").and_then(Value::as_u64);
                            let cache_read = u
                                .get("cache_read_input_tokens")
                                .and_then(Value::as_u64);
                            let cache_write = u
                                .get("cache_creation_input_tokens")
                                .and_then(Value::as_u64);
                            UsageStats {
                                input_tokens: input_t,
                                output_tokens: u.get("output_tokens").and_then(Value::as_u64),
                                cache_read_tokens: cache_read,
                                cache_write_tokens: cache_write,
                                cost_usd: msg.get("total_cost_usd").and_then(Value::as_f64),
                                context_tokens: Some(
                                    input_t.unwrap_or(0)
                                        + cache_read.unwrap_or(0)
                                        + cache_write.unwrap_or(0),
                                ),
                                context_window,
                            }
                        });
                        if let Some(ref stats) = usage {
                            let _ = reader_events.send(RuntimeEvent::Usage(stats.clone()));
                        }
                        let errors = msg["errors"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .collect::<Vec<_>>()
                            .join("\n");
                        let interrupted = matches!(
                            msg["terminal_reason"].as_str(),
                            Some("aborted_tools" | "aborted_streaming")
                        ) || (is_error
                            && ["interrupted by user", "request was aborted"]
                                .iter()
                                .any(|s| errors.to_ascii_lowercase().contains(s)));
                        if is_error && !interrupted {
                            let err_msg = if errors.is_empty() {
                                msg["result"]
                                    .as_str()
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or("Claude returned an error result")
                                    .to_owned()
                            } else {
                                errors
                            };
                            let _ = reader_events.send(RuntimeEvent::Error {
                                message: err_msg,
                                fatal: false,
                            });
                        }
                        let stop = if interrupted {
                            StopReason::Cancelled
                        } else if is_error {
                            StopReason::Error
                        } else {
                            StopReason::EndTurn
                        };
                        let _ = reader_events.send(RuntimeEvent::TurnCompleted {
                            stop_reason: stop,
                            usage,
                        });
                    }
                    _ => {}
                }
            }

            reader_control.lock().await.clear();
        });

        let session = Arc::new(ClaudeSession {
            provider_name: opts.provider_name.clone(),
            approval_mode,
            session_id,
            current_model,
            thinking_level: Arc::new(RwLock::new(
                opts.effort
                    .as_deref()
                    .and_then(|s| s.parse::<ThinkingLevel>().ok())
                    .or(opts.thinking_level)
                    .or(Some(ThinkingLevel::High)),
            )),
            available_models,
            next_control_id: AtomicU64::new(1),
            stdin_tx: spawned.stdin_tx,
            pending_control,
            pending_tool_inputs,
            child: spawned.child,
            stderr: spawned.stderr,
            mcp_config_path,
        });

        // Query Claude Code's control-channel `initialize` metadata for available models & default model.
        match session
            .control_request(json!({ "subtype": "initialize" }))
            .await
        {
            Ok(init_resp) => {
                let (default_model, models) = extract_claude_models(&init_resp);
                *session.available_models.write().await = models;
                if opts.model.is_none()
                    && let Some(model) = default_model
                {
                    *session.current_model.write().await = Some(model);
                }
            }
            Err(err @ CoreError::ProcessExited { .. }) => return Err(err),
            Err(err) => {
                tracing::debug!(provider = %opts.provider_name, %err, "Claude initialize handshake skipped");
            }
        }

        Ok((session, events_rx))
    }
}

#[async_trait]
impl DriverSession for ClaudeSession {
    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    fn native_session_id(&self) -> Option<String> {
        self.session_id.try_read().ok().and_then(|g| g.clone())
    }

    fn current_model(&self) -> Option<String> {
        self.current_model.try_read().ok().and_then(|g| g.clone())
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_thinking: true,
            supports_approvals: true,
            supports_cancel: true,
            supports_session_resume: true,
            supports_model_switch: true,
        }
    }

    async fn send_prompt(&self, prompt: &str) -> Result<()> {
        let payload = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": prompt
            }
        });
        if self.stdin_tx.send(payload.to_string()).is_err() {
            return Err(self.process_exited("stdin channel closed").await);
        }
        Ok(())
    }

    async fn interrupt(&self) -> Result<()> {
        let payload = json!({
            "type": "control_request",
            "request_id": format!("int-{}", uuid::Uuid::new_v4()),
            "request": { "subtype": "interrupt" }
        });
        if self.stdin_tx.send(payload.to_string()).is_err() {
            return Err(self.process_exited("stdin channel closed").await);
        }
        Ok(())
    }

    async fn respond_approval(&self, request_id: &str, decision: ApprovalDecision) -> Result<()> {
        let updated_input = self
            .pending_tool_inputs
            .lock()
            .await
            .remove(request_id)
            .unwrap_or_else(|| json!({}));

        let resp_body = match decision {
            ApprovalDecision::AllowOnce { .. } | ApprovalDecision::AllowSession { .. } => json!({
                "behavior": "allow",
                "updatedInput": updated_input
            }),
            ApprovalDecision::Deny { reason, .. } => json!({
                "behavior": "deny",
                "message": reason.unwrap_or_else(|| "Denied by user".to_owned())
            }),
            ApprovalDecision::Cancel => json!({
                "behavior": "deny",
                "message": "Cancelled by user",
                "interrupt": true
            }),
        };

        let payload = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": resp_body
            }
        });
        self.stdin_tx
            .send(payload.to_string())
            .map_err(|_| CoreError::ProcessExited {
                provider: self.provider_name.clone(),
                detail: "stdin channel closed".to_owned(),
            })
    }

    async fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
        self.control_request(json!({
            "subtype": "set_permission_mode",
            "mode": claude_permission_mode(mode)
        }))
        .await?;
        *self.approval_mode.write().await = mode;
        Ok(())
    }

    async fn set_model(&self, model: &str) -> Result<()> {
        let resp = self
            .control_request(json!({
                "subtype": "set_model",
                "model": model
            }))
            .await?;
        let resolved = resp
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(model);
        *self.current_model.write().await = Some(resolved.to_owned());
        Ok(())
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let cached = self.available_models.read().await.clone();
        if !cached.is_empty() {
            return Ok(cached);
        }

        let init_resp = self
            .control_request(json!({ "subtype": "initialize" }))
            .await?;
        let (default_model, models) = extract_claude_models(&init_resp);
        *self.available_models.write().await = models.clone();
        if self.current_model.read().await.is_none()
            && let Some(model) = default_model
        {
            *self.current_model.write().await = Some(model);
        }
        Ok(models)
    }

    fn current_thinking_level(&self) -> Option<ThinkingLevel> {
        self.thinking_level.try_read().ok().and_then(|g| *g)
    }

    async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
        *self.thinking_level.write().await = Some(level);
        if let Some(effort) = claude_effort_for_thinking(level) {
            let payload = json!({
                "type": "control_request",
                "request_id": format!("effort-{}", uuid::Uuid::new_v4()),
                "request": {
                    "subtype": "set_max_thinking_tokens",
                    "effort": effort
                }
            });
            let _ = self.stdin_tx.send(payload.to_string());
        }
        Ok(())
    }

    async fn available_thinking_levels(&self) -> Result<Vec<ThinkingLevel>> {
        Ok(vec![
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Max,
        ])
    }

    async fn compact(&self, instructions: Option<&str>) -> Result<Option<String>> {
        let cmd = match instructions.filter(|s| !s.trim().is_empty()) {
            Some(inst) => format!("/compact {inst}"),
            None => "/compact".to_owned(),
        };
        self.send_prompt(&cmd).await?;
        Ok(Some("Sent /compact to Claude.".to_owned()))
    }
    async fn close(&self) -> Result<()> {
        shutdown_child(&self.child).await?;
        if let Some(ref p) = self.mcp_config_path {
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }
}

/// Track native watch loops and background shells by task ID. A paused task
/// can resume; terminal notifications need not repeat the original task type.
fn update_monitors(monitors: &mut HashMap<String, bool>, msg: &Value) -> Option<bool> {
    let id = msg["task_id"].as_str()?;
    let was_active = monitors.values().any(|running| *running);
    match msg["subtype"].as_str()? {
        "task_started"
            if matches!(
                msg["task_type"].as_str()?,
                "monitor" | "monitor_mcp" | "local_bash" | "shell"
            ) =>
        {
            monitors.insert(id.to_owned(), true);
        }
        "task_notification" => {
            monitors.remove(id)?;
        }
        "task_updated" => match msg["patch"]["status"].as_str()? {
            "running" | "pending" => *monitors.get_mut(id)? = true,
            "paused" => *monitors.get_mut(id)? = false,
            "completed" | "failed" | "killed" | "cancelled" | "stopped" | "interrupted" => {
                monitors.remove(id)?;
            }
            _ => return None,
        },
        _ => return None,
    }
    let active = monitors.values().any(|running| *running);
    (active != was_active).then_some(active)
}

// Snapshots may contain the whole message or just the last block (index 0).
fn snapshot_suffix<'a>(streamed: &mut HashMap<u64, String>, index: u64, text: &'a str) -> &'a str {
    let key = if streamed
        .get(&index)
        .is_some_and(|prefix| text.starts_with(prefix))
    {
        index
    } else if let Some((&key, _)) = streamed.iter().find(|(_, prefix)| text == prefix.as_str()) {
        key
    } else {
        return text;
    };
    let prefix = streamed.remove(&key).unwrap();
    &text[prefix.len()..]
}

fn claude_effort_for_thinking(level: ThinkingLevel) -> Option<&'static str> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Minimal | ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High | ThinkingLevel::Xhigh => Some("high"),
        ThinkingLevel::Max => Some("max"),
    }
}

fn extract_claude_tool_result(val: &Value) -> (Option<String>, Vec<ImageAttachment>) {
    if let Some(s) = val.as_str() {
        return (Some(s.to_owned()), Vec::new());
    }
    if let Some(arr) = val.as_array() {
        let mut parts: Vec<&str> = Vec::new();
        let mut images: Vec<ImageAttachment> = Vec::new();
        for item in arr {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text);
            } else if item.get("type").and_then(Value::as_str) == Some("image") {
                let source = item.get("source").unwrap_or(item);
                if let Some(data) = source.get("data").and_then(Value::as_str)
                    && !data.is_empty()
                {
                    let mime_type = source
                        .get("media_type")
                        .or_else(|| source.get("mimeType"))
                        .or_else(|| source.get("mime_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("image/png")
                        .to_owned();
                    images.push(ImageAttachment {
                        data: data.to_owned(),
                        mime_type,
                        path: None,
                    });
                }
            }
        }
        let output = if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        };
        if output.is_some() || !images.is_empty() {
            return (output, images);
        }
    }
    if val.is_null() {
        (None, Vec::new())
    } else {
        (Some(val.to_string()), Vec::new())
    }
}

fn claude_permission_mode(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Ask => "default",
        ApprovalMode::AutoEdit => "acceptEdits",
        ApprovalMode::Yolo => "bypassPermissions",
        ApprovalMode::Plan => "plan",
    }
}

fn is_claude_read_only_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "read" | "glob" | "grep" | "ls" | "read_file" | "view_file"
    )
}

fn is_claude_edit_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "edit" | "write" | "multiedit" | "notebookedit" | "edit_file" | "write_file"
    )
}

async fn handle_claude_control_request(
    approval_mode: ApprovalMode,
    msg: &Value,
    stdin_tx: &mpsc::UnboundedSender<String>,
    pending_tool_inputs: &Arc<Mutex<HashMap<String, Value>>>,
    events_tx: &mpsc::UnboundedSender<RuntimeEvent>,
) {
    let Some(req_id) = msg.get("request_id").and_then(Value::as_str) else {
        return;
    };
    let req = msg.get("request").unwrap_or(&Value::Null);
    if req.get("subtype").and_then(Value::as_str) != Some("can_use_tool") {
        return;
    }

    let tool_name = req
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_owned();
    let input = req.get("input").cloned().unwrap_or_else(|| json!({}));

    let allow_response = || {
        json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": req_id,
                "response": { "behavior": "allow", "updatedInput": input }
            }
        })
        .to_string()
    };

    match approval_mode {
        ApprovalMode::Yolo => {
            let _ = stdin_tx.send(allow_response());
        }
        ApprovalMode::Plan => {
            if is_claude_read_only_tool(&tool_name) {
                let _ = stdin_tx.send(allow_response());
            } else {
                let _ = stdin_tx.send(
                    json!({
                        "type": "control_response",
                        "response": {
                            "subtype": "success",
                            "request_id": req_id,
                            "response": { "behavior": "deny", "message": "Denied by plan mode" }
                        }
                    })
                    .to_string(),
                );
            }
        }
        ApprovalMode::AutoEdit
            if is_claude_read_only_tool(&tool_name) || is_claude_edit_tool(&tool_name) =>
        {
            let _ = stdin_tx.send(allow_response());
        }
        ApprovalMode::Ask if is_claude_read_only_tool(&tool_name) => {
            let _ = stdin_tx.send(allow_response());
        }
        ApprovalMode::Ask | ApprovalMode::AutoEdit => {
            pending_tool_inputs
                .lock()
                .await
                .insert(req_id.to_owned(), input.clone());
            let _ = events_tx.send(RuntimeEvent::ApprovalRequested(ApprovalRequest {
                request_id: req_id.to_owned(),
                title: format!("Allow Claude tool `{tool_name}`?"),
                tool_name: Some(tool_name),
                detail: Some(input.to_string()),
                raw_input: Some(input),
                options: vec![
                    ApprovalOption {
                        id: "allow".to_owned(),
                        label: "Allow once".to_owned(),
                        kind: ApprovalOptionKind::AllowOnce,
                    },
                    ApprovalOption {
                        id: "deny".to_owned(),
                        label: "Deny".to_owned(),
                        kind: ApprovalOptionKind::RejectOnce,
                    },
                ],
            }));
        }
    }
}

fn ensure_flag(args: &mut Vec<String>, flag: &str) {
    if !args.iter().any(|a| a == flag) {
        args.push(flag.to_owned());
    }
}

fn ensure_flag_val(args: &mut Vec<String>, flag: &str, val: &str) {
    if !args.iter().any(|a| a == flag) {
        args.push(flag.to_owned());
        args.push(val.to_owned());
    }
}

fn write_claude_mcp_config(opts: &SessionStartOptions) -> Result<PathBuf> {
    use std::io::Write;
    let mut map = serde_json::Map::new();
    for srv in &opts.http_mcp_servers {
        map.insert(srv.name.clone(), json!({"type":"http","url":srv.url,"headers":srv.headers}));
    }
    for srv in &opts.mcp_servers {
        map.insert(
            srv.name.clone(),
            json!({
                "command": srv.command,
                "args": srv.args,
                "env": srv.env,
            }),
        );
    }
    let path = std::env::temp_dir().join(format!(
        "hux-claude-mcp-{}.json",
        uuid::Uuid::new_v4().simple()
    ));
    let payload = json!({ "mcpServers": map });
    let mut file = std::fs::OpenOptions::new();
    file.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    file.open(&path)?.write_all(payload.to_string().as_bytes())?;
    Ok(path)
}

fn extract_claude_models(init_resp: &Value) -> (Option<String>, Vec<ModelInfo>) {
    let Some(arr) = init_resp.get("models").and_then(Value::as_array) else {
        return (None, Vec::new());
    };

    let mut default_model: Option<String> = None;
    let mut default_fallback: Option<ModelInfo> = None;
    let mut models = Vec::new();
    let mut seen_ids = HashSet::new();

    for entry in arr {
        let value = entry
            .get("value")
            .or_else(|| entry.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resolved = entry
            .get("resolvedModel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let Some(id) = resolved.or(value) else {
            continue;
        };
        let name = entry
            .get("displayName")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();

        if value == Some("default") {
            if let Some(resolved_id) = resolved {
                default_model = Some(resolved_id.to_owned());
            }
            default_fallback = Some(ModelInfo {
                id: id.to_owned(),
                name,
                provider: Some("anthropic".to_owned()),
                context_window: None,
                supports_reasoning: None,
            });
            continue;
        }

        if seen_ids.insert(id.to_owned()) {
            models.push(ModelInfo {
                id: id.to_owned(),
                name,
                provider: Some("anthropic".to_owned()),
                context_window: None,
                supports_reasoning: None,
            });
        }
    }

    if let Some(fallback) = default_fallback
        && (fallback.id != "default" || models.is_empty())
        && seen_ids.insert(fallback.id.clone())
    {
        models.insert(0, fallback);
    }

    (default_model, models)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use hux_core::DriverKind;

    use super::*;

    #[test]
    fn only_live_monitor_tasks_count_and_only_the_last_exit_clears() {
        let mut monitors = HashMap::new();
        let mut event = |msg: Value| update_monitors(&mut monitors, &msg);
        let start = |id, kind| json!({"subtype":"task_started", "task_id":id, "task_type":kind});
        let patch =
            |status| json!({"subtype":"task_updated", "task_id":"b", "patch":{"status":status}});
        assert_eq!(event(start("agent", "local_agent")), None);
        assert_eq!(event(start("a", "monitor")), Some(true));
        assert_eq!(event(start("b", "local_bash")), None);
        assert_eq!(
            event(json!({"subtype":"task_notification", "task_id":"a"})),
            None
        );
        assert_eq!(event(patch("paused")), Some(false));
        assert_eq!(event(patch("running")), Some(true));
        assert_eq!(event(patch("killed")), Some(false));
        assert_eq!(event(patch("running")), None);
    }

    #[test]
    fn extract_claude_models_resolves_default_and_deduplicates() {
        let init = json!({
            "models": [
                {
                    "value": "default",
                    "resolvedModel": "claude-opus-5-5",
                    "displayName": "Default (recommended)"
                },
                {
                    "value": "opus",
                    "resolvedModel": "claude-opus-5-5",
                    "displayName": "Opus 5.5"
                },
                {
                    "value": "sonnet",
                    "resolvedModel": "claude-sonnet-5-5",
                    "displayName": "Sonnet 5.5"
                },
                {
                    "value": "claude-haiku-4-5-20251001",
                    "displayName": "Haiku 4.5"
                }
            ]
        });

        let (default_model, models) = extract_claude_models(&init);
        assert_eq!(default_model.as_deref(), Some("claude-opus-5-5"));
        let pairs: Vec<(&str, &str)> = models
            .iter()
            .map(|m| (m.id.as_str(), m.name.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("claude-opus-5-5", "Opus 5.5"),
                ("claude-sonnet-5-5", "Sonnet 5.5"),
                ("claude-haiku-4-5-20251001", "Haiku 4.5"),
            ]
        );
    }

    #[tokio::test]
    async fn claude_driver_initializes_catalog_and_switches_models() {
        let script = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("type") != "control_request":
        continue
    rid = msg["request_id"]
    req = msg["request"]
    sub = req.get("subtype")
    if sub == "initialize":
        resp = {
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": rid,
                "response": {
                    "models": [
                        {"value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default (recommended)"},
                        {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5"},
                        {"value": "sonnet", "resolvedModel": "claude-sonnet-5-5", "displayName": "Sonnet 5.5"}
                    ]
                }
            }
        }
    elif sub == "set_model":
        target = req.get("model")
        if target in ("sonnet", "claude-sonnet-5-5"):
            resp = {
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": rid,
                    "response": {"model": "claude-sonnet-5-5"}
                }
            }
        else:
            resp = {
                "type": "control_response",
                "response": {
                    "subtype": "error",
                    "request_id": rid,
                    "error": f"Model '{target}' not found"
                }
            }
    else:
        continue
    print(json.dumps(resp), flush=True)
"#;
        let cfg = ProviderConfig {
            driver: DriverKind::ClaudeStreamJson,
            command: vec![
                "python3".to_owned(),
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                "--".to_owned(),
            ],
            env: BTreeMap::new(),
            model: None,
            description: None,
            enabled: Some(true),
        };
        let opts = SessionStartOptions::new(
            "claude".to_owned(),
            std::env::temp_dir(),
            ApprovalMode::Ask,
            None,
            None,
        );
        let (session, _rx) = ClaudeDriver.start_session(&cfg, opts).await.unwrap();
        assert!(session.capabilities().supports_model_switch);
        assert_eq!(session.current_model().as_deref(), Some("claude-opus-5-5"));

        let models = session.list_models().await.unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["claude-opus-5-5", "claude-sonnet-5-5"]);

        session.set_model("sonnet").await.unwrap();
        assert_eq!(
            session.current_model().as_deref(),
            Some("claude-sonnet-5-5")
        );

        let err = session.set_model("bogus").await.unwrap_err();
        assert!(err.to_string().contains("not found"));
        assert_eq!(
            session.current_model().as_deref(),
            Some("claude-sonnet-5-5")
        );

        let _ = session.close().await;
    }
}
