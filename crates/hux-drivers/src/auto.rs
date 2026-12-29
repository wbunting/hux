//! A logical session with one concrete child at a time. Only this task consumes
//! child events; failed attempts never complete the caller's turn.
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use hux_core::driver::{PromptDispatch, PromptImage};
use hux_core::{
    ApprovalDecision, ApprovalMode, Config, CoreError, DriverCapabilities, DriverFactory,
    DriverSession, ImageAttachment, ModelInfo, Result, RuntimeEvent, SessionStartOptions,
    SlashCommandInfo, StopReason, ThinkingLevel, UiDialogResponse,
};
use hux_pi_compat::PiCompatRegistry;
use tokio::sync::{mpsc, oneshot, watch};

type CloseReply = oneshot::Sender<std::result::Result<(), String>>;

type Child = Arc<dyn DriverSession>;
type Events = mpsc::UnboundedReceiver<RuntimeEvent>;
// Retirement drops the event stream immediately; only the driver survives a close retry.
type RankedChild = (Child, Option<Events>);
/// A subscription belongs to the ranked session, not to its current child.
/// The ranking entry (provider, effective model) a child was started from.
type Entry = (String, Option<String>);

/// Resume cursor persisted as the session's native id, like T3 Code's per-thread
/// `resumeCursor`: the concrete ranked child plus that child's own session id.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cursor {
    provider: String,
    model: Option<String>,
    native: String,
}
impl Cursor {
    fn encode(entry: &Entry, native: &str) -> String {
        serde_json::json!({
            "auto": 1,
            "provider": entry.0,
            "model": entry.1,
            "native": native,
        })
        .to_string()
    }
    fn decode(raw: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        (value["auto"] == 1).then_some(())?;
        Some(Self {
            provider: value["provider"].as_str()?.to_owned(),
            model: value["model"].as_str().map(str::to_owned),
            native: value["native"]
                .as_str()
                .filter(|s| !s.is_empty())?
                .to_owned(),
        })
    }
}

struct Active {
    // Snapshot the native session and its routing identity under one lock.
    child: RwLock<Option<(Child, Entry)>>,
    changes: watch::Sender<u64>,
    forwarder: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}
impl Active {
    fn replace(&self, child: Option<(Child, Entry)>) {
        let mut task = self.forwarder.lock().unwrap();
        if let Some(old) = task.take() {
            old.abort();
        }
        let changes = child.as_ref().and_then(|(c, _)| c.config_option_changes());
        *self.child.write().unwrap() = child;
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
        if let Some(mut rx) = changes {
            let tx = self.changes.clone();
            *task = Some(tokio::spawn(async move {
                while rx.changed().await.is_ok() {
                    tx.send_modify(|n| *n = n.wrapping_add(1));
                }
            }));
        }
    }
}

fn writable_option(option: &serde_json::Value) -> bool {
    option["id"]
        .as_str()
        .is_some_and(|id| !matches!(id, "model" | "approval" | "provider"))
        && option["category"] != "model"
}

fn error(message: impl Into<String>) -> CoreError {
    CoreError::Protocol {
        provider: "auto".into(),
        message: message.into(),
    }
}

fn unavailable(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    hux_core::herdr::is_rate_limit_error_message(&lower)
        || [
            "quota reached",
            "quota exhausted",
            "usage limit",
            "resource_exhausted",
            "overloaded",
            "service unavailable",
            "temporarily unavailable",
            "connection refused",
            "connection reset",
            "closed stdout",
            "process exited",
            "502 bad gateway",
            "503",
            "504 gateway",
        ]
        .iter()
        .any(|s| lower.contains(s))
}

fn antigravity_quota_banner(text: &str) -> Option<&str> {
    let line = text.trim_end().rsplit('\n').next()?.trim();
    let reset = line.strip_prefix("⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in ")?.strip_suffix('.')?;
    (!reset.is_empty()
        && reset
            .bytes()
            .all(|b| b.is_ascii_digit() || b"dhms ".contains(&b)))
    .then_some(line)
}

/// Sent to the next ranked child when the current one fails during a turn it
/// started itself (e.g. a monitor wake), so there's no user prompt to replay.
const BACKGROUND_CONTINUE: &str = "The previous model failed while handling an automatic wake (such as a monitor event or background job), before it could finish. Its process has been replaced, so monitors and background jobs it started are gone. Check their results directly, restart any that are still needed, then continue the work in progress.";

/// The failure that should hand a turn to the next ranked child, if any.
fn failover_reason(event: &RuntimeEvent) -> Option<String> {
    match event {
        RuntimeEvent::Error { message, fatal } if *fatal || unavailable(message) => {
            Some(message.clone())
        }
        RuntimeEvent::RateLimit(info)
            if matches!(
                info.status.to_ascii_lowercase().as_str(),
                "rejected" | "blocked" | "exceeded" | "exhausted" | "rate_limited"
            ) =>
        {
            Some(format!("rate limit: {}", info.status))
        }
        _ => None,
    }
}

/// Record streamed text and tool calls as handoff context.
fn record_work(work: &mut String, event: &RuntimeEvent) {
    match event {
        RuntimeEvent::TextDelta { text } => append_tail(work, text),
        RuntimeEvent::ToolCall {
            id,
            title,
            status,
            input,
            output,
            ..
        } => append_tail(
            work,
            &format!(
                "\n[tool {id}: {title} {status:?}] {} {}\n",
                input.as_ref().map(ToString::to_string).unwrap_or_default(),
                output.as_deref().unwrap_or_default()
            ),
        ),
        _ => {}
    }
}

/// Keep the freshest context, without splitting a UTF-8 character or growing
/// memory with every streamed chunk for the lifetime of the session.
fn append_tail(buf: &mut String, text: &str) {
    buf.push_str(text);
    if buf.len() > 16_000 {
        buf.drain(..buf.ceil_char_boundary(buf.len() - 16_000));
    }
}

const PROVIDER_COOLDOWN_TTL: Duration = Duration::from_secs(180);

struct Chain {
    // A single profile anywhere makes every transition account-sensitive.
    account_ranking: bool,
    config: Config,
    factory: Arc<dyn DriverFactory>,
    compat: PiCompatRegistry,
    opts: SessionStartOptions,
    approval_mode: Arc<RwLock<ApprovalMode>>,
    index: usize,
    /// Ranking index the current turn started on. A failing turn may wrap
    /// around to earlier entries, but never back to this one.
    turn_start: usize,
    /// Entry of the child most recently opened.
    current: Option<Entry>,
    /// A persisted cursor to reattach to before consulting the ranking.
    resume: Option<Cursor>,
    /// Transcript from before this process resumed the session, for any handoff.
    transcript: Option<String>,
    /// The current child started without the conversation; replay it first.
    needs_replay: bool,
    /// The current child reattached natively but hasn't completed a turn yet.
    unproven_resume: bool,
    tx: mpsc::UnboundedSender<RuntimeEvent>,
}

impl Chain {
    /// Start a turn on the current ranking entry.
    fn begin_turn(&mut self) {
        if self.index >= self.config.defaults.ranking.len() {
            self.index = 0;
        }
        self.turn_start = self.index;
    }
    /// Move to the next entry, wrapping around. Returns false once every entry
    /// has been tried this turn; the next turn then starts from the top.
    fn advance(&mut self) -> bool {
        self.index = (self.index + 1) % self.config.defaults.ranking.len();
        if self.index == self.turn_start {
            self.index = 0;
            self.turn_start = 0;
            return false;
        }
        true
    }
    fn notice(&self, message: String) {
        let _ = self.tx.send(RuntimeEvent::Notice {
            level: "info".into(),
            message,
        });
    }
    fn clear_monitors(&self) {
        if !self.opts.emit_unsolicited_events {
            return;
        }
        for key in hux_core::events::MONITOR_KEYS {
            let _ = self.tx.send(RuntimeEvent::UiStatus {
                key: key.into(),
                text: None,
            });
        }
    }

    fn report_child(&self, driver: &Child) {
        let provider = driver.provider_name().to_owned();
        let model = driver
            .current_model()
            .map_or_else(|| provider.clone(), |m| format!("{provider}:{m}"));
        let native_session_id = self
            .current
            .as_ref()
            .zip(driver.native_session_id())
            .map(|(entry, native)| Cursor::encode(entry, &native));
        let _ = self.tx.send(RuntimeEvent::SessionStarted {
            provider,
            native_session_id,
            model: Some(model),
        });
    }

    fn entry_model(&self, entry: &hux_core::RankedProvider) -> Option<String> {
        entry.model.clone().or_else(|| {
            self.config
                .provider(&entry.provider)
                .ok()
                .and_then(|cfg| cfg.model.clone())
        })
    }

    fn entry_key(&self, index: usize) -> Entry {
        let entry = &self.config.defaults.ranking[index];
        (entry.provider.clone(), self.entry_model(entry))
    }

    fn entry_label(&self, index: usize) -> String {
        let entry = &self.config.defaults.ranking[index];
        let model = self.entry_model(entry);
        format!(
            "{}{}{}",
            entry.provider,
            model.as_ref().map_or(String::new(), |m| format!(" ({m})")),
            entry
                .effort
                .as_ref()
                .map_or(String::new(), |e| format!(" [{e}]"))
        )
    }

    fn cooldown_store(&self) -> Option<hux_core::SessionStore> {
        if self.opts.ephemeral {
            return None;
        }
        hux_core::SessionStore::open(&self.config.store_path()).ok()
    }

    fn record_cooldown(&self, entry: &Entry, reason: &str) {
        if let Some(store) = self.cooldown_store() {
            let _ = store.record_provider_cooldown(
                &entry.0,
                entry.1.as_deref(),
                reason,
                PROVIDER_COOLDOWN_TTL,
            );
        }
    }

    fn clear_cooldown(&self, entry: &Entry) {
        if let Some(store) = self.cooldown_store() {
            let _ = store.clear_provider_cooldown(&entry.0, entry.1.as_deref());
        }
    }

    /// Skip entries currently in persisted cooldown (e.g. recent 503/quota failure).
    /// If every entry is in cooldown on initial open, fall back to the one expiring soonest.
    fn skip_cooled_entries(&mut self, initial_open: bool) {
        let len = self.config.defaults.ranking.len();
        if len <= 1 {
            return;
        }
        let Some(store) = self.cooldown_store() else {
            return;
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let start = self.index;
        let mut earliest: Option<(usize, i64)> = None;
        for step in 0..len {
            let idx = (start + step) % len;
            if !initial_open && step > 0 && idx == self.turn_start {
                return;
            }
            let (provider, model) = self.entry_key(idx);
            let cooldown = store
                .active_provider_cooldown(&provider, model.as_deref())
                .ok()
                .flatten();
            match cooldown {
                None => {
                    self.index = idx;
                    if initial_open {
                        self.turn_start = idx;
                    }
                    return;
                }
                Some(cd) => {
                    if earliest.is_none_or(|(_, exp)| cd.expires_at_ms < exp) {
                        earliest = Some((idx, cd.expires_at_ms));
                    }
                    let rem = cd.remaining_secs(now_ms);
                    let label = self.entry_label(idx);
                    self.notice(format!(
                        "Auto skipped {label} (cooldown {rem}s: {})",
                        cd.reason
                    ));
                }
            }
        }
        if initial_open && let Some((idx, _)) = earliest {
            self.index = idx;
            self.turn_start = idx;
        }
    }

    async fn open(&mut self) -> Result<(Child, Events)> {
        // A fallback or later reconnect is still worth announcing.
        let quiet_primary = std::mem::take(&mut self.opts.quiet_primary);
        if let Some(cursor) = self.resume.take() {
            let ranking = &self.config.defaults.ranking;
            match ranking
                .iter()
                .position(|e| e.provider == cursor.provider && self.entry_model(e) == cursor.model)
            {
                Some(index) => match self.try_entry(index, Some(&cursor.native)).await? {
                    Ok((child, events, entry, label)) => {
                        self.index = index;
                        self.current = Some(entry);
                        // A harness that silently started a new session lost its history.
                        let resumed = child
                            .native_session_id()
                            .is_none_or(|native| native == cursor.native);
                        self.unproven_resume = resumed;
                        self.needs_replay = !resumed;
                        self.notice(if resumed {
                            format!("Auto resumed {label}")
                        } else {
                            format!("Auto started a new {label} session; replaying the transcript")
                        });
                        return Ok((child, events));
                    }
                    Err(err) => self.notice(format!(
                        "Auto could not resume {err}; selecting a provider again"
                    )),
                },
                None => self.notice(format!(
                    "Auto could not resume {}: no longer in defaults.ranking",
                    cursor.provider
                )),
            }
        }
        if self.index >= self.config.defaults.ranking.len() {
            self.index = 0;
        }
        self.skip_cooled_entries(self.current.is_none());
        loop {
            let entry_key = self.entry_key(self.index);
            match self.try_entry(self.index, None).await? {
                Ok((child, events, entry, label)) => {
                    self.current = Some(entry);
                    self.unproven_resume = false;
                    // A fresh child knows nothing; the first prompt carries the
                    // conversation (empty for a brand-new session).
                    self.needs_replay = true;
                    if !quiet_primary || self.index != 0 {
                        self.notice(format!("Auto selected {label}"));
                    }
                    return Ok((child, events));
                }
                Err(last) => {
                    self.record_cooldown(&entry_key, &last);
                    self.notice(format!("Auto skipped {last}"));
                    if self.advance() {
                        continue;
                    }
                    return Err(error(format!("auto ranking exhausted: {last}")));
                }
            }
        }
    }

    async fn try_entry(
        &self,
        index: usize,
        resume: Option<&str>,
    ) -> Result<std::result::Result<(Child, Events, Entry, String), String>> {
        let entry = &self.config.defaults.ranking[index];
        let cfg = self.config.provider(&entry.provider)?;
        if !self.opts.ephemeral {
            hux_core::agents_md::warn_on_launch(&entry.provider, cfg);
        }
        let mut opts = self.opts.clone();
        opts.approval = *self.approval_mode.read().unwrap();
        opts.provider_name.clone_from(&entry.provider);
        opts.model = entry.model.clone().or_else(|| cfg.model.clone());
        opts.resume_native_id = resume.map(str::to_owned);
        opts.require_model = true;
        opts.pin_model = opts.model.is_some();
        opts.effort.clone_from(&entry.effort);
        if let Some(level) = entry
            .effort
            .as_deref()
            .and_then(|e| e.parse::<ThinkingLevel>().ok())
        {
            opts.thinking_level = Some(level);
        }
        // Auto sessions can change harnesses mid-turn. Keep portable declarative
        // resources, but don't start a frontend-bound JS sidecar for a transient child.
        self.compat
            .prepare_session(&self.config.pi_compat, cfg.driver, &mut opts)
            .await;
        let label = format!(
            "{}{}{}",
            entry.provider,
            opts.model
                .as_ref()
                .map_or(String::new(), |m| format!(" ({m})")),
            entry
                .effort
                .as_ref()
                .map_or(String::new(), |e| format!(" [{e}]"))
        );
        let started: Entry = (entry.provider.clone(), opts.model.clone());
        Ok(
            match tokio::time::timeout(
                Duration::from_secs(45),
                self.factory.start(&entry.provider, cfg, opts),
            )
            .await
            {
                Ok(Ok((child, events))) => Ok((child, events, started, label)),
                Ok(Err(CoreError::SpawnFailed { source, .. }))
                    if self.account_ranking && source.kind() == std::io::ErrorKind::NotFound =>
                {
                    Err(format!("{label}: executable not found"))
                }
                Ok(Err(err)) if self.account_ranking => return Err(err),
                Ok(Err(err)) => Err(format!("{label}: {err}")),
                Err(_) => Err(format!("{label}: startup timed out")),
            },
        )
    }
}

struct AutoSession {
    local_approval_revision: AtomicU64,
    active: Arc<Active>,
    approval_mode: Arc<RwLock<ApprovalMode>>,
    busy: Arc<AtomicBool>,
    prompts: mpsc::UnboundedSender<Turn>,
    cancel: watch::Sender<u64>,
    close: mpsc::UnboundedSender<CloseReply>,
    stopped: Arc<AtomicBool>,
}

/// A queued user turn: prompt text plus any inline images.
type Turn = (String, Vec<ImageAttachment>);

type ApprovalWrite = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
impl AutoSession {
    fn stage_approval(&self, mode: ApprovalMode) -> (u64, Result<(Child, ApprovalWrite)>) {
        let active = self.active.child.read().unwrap();
        let _policy = self.approval_mode.read().unwrap();
        let revision = self.local_approval_revision.load(Ordering::Relaxed);
        let staged = active
            .as_ref()
            .map(|(child, _)| (child.clone(), child.clone().prepare_approval_write(mode)))
            .ok_or_else(|| error("no active provider"));
        (revision, staged)
    }
    async fn finish_approval(
        &self,
        mode: ApprovalMode,
        revision: u64,
        (child, write): (Child, ApprovalWrite),
    ) -> Result<()> {
        write.await?;
        // Commit before retirement (so the replacement inherits this policy),
        // or reject the write. Never update the chain on a retired child's word.
        let active = self.active.child.read().unwrap();
        if !active
            .as_ref()
            .is_some_and(|(current, _)| Arc::ptr_eq(&child, current))
        {
            return Err(error("ranked approval target changed"));
        }
        let mut policy = self.approval_mode.write().unwrap();
        if self.local_approval_revision.load(Ordering::Relaxed) != revision {
            return Err(error("approval write superseded"));
        }
        *policy = mode;
        Ok(())
    }
    fn child(&self) -> Result<Child> {
        self.active
            .child
            .read()
            .unwrap()
            .as_ref()
            .map(|(child, _)| child.clone())
            .ok_or_else(|| error("no active provider"))
    }
}

#[async_trait]
impl DriverSession for AutoSession {
    /// Ranked turns carry images to whichever child runs them; a child without image
    /// support fails the turn rather than dropping them. Before a child starts, offer it.
    fn supports_image_prompts(&self) -> bool {
        self.child().map_or(true, |c| c.supports_image_prompts())
    }
    fn provider_name(&self) -> &'static str {
        "auto"
    }
    fn native_session_id(&self) -> Option<String> {
        let active = self.active.child.read().unwrap();
        let (child, entry) = active.as_ref()?;
        Some(Cursor::encode(entry, &child.native_session_id()?))
    }
    fn current_model(&self) -> Option<String> {
        self.child().ok().map(|c| {
            c.current_model().map_or_else(
                || c.provider_name().into(),
                |m| format!("{}:{m}", c.provider_name()),
            )
        })
    }
    fn capabilities(&self) -> DriverCapabilities {
        if let Ok(child) = self.child() {
            let mut caps = child.capabilities();
            caps.supports_streaming = true;
            caps.supports_approvals = true;
            caps.supports_cancel = true;
            caps.supports_model_switch = false;
            return caps;
        }
        DriverCapabilities {
            supports_streaming: true,
            supports_approvals: true,
            supports_cancel: true,
            ..Default::default()
        }
    }
    async fn send_prompt(&self, prompt: &str) -> Result<()> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(error("turn already running"));
        }
        self.prompts.send((prompt.into(), Vec::new())).map_err(|_| {
            self.busy.store(false, Ordering::SeqCst);
            error("ranked session is closing")
        })
    }
    async fn dispatch_registered_with_images(
        &self,
        prompt: &str,
        images: &[PromptImage<'_>],
        _registration: Option<watch::Receiver<u64>>,
    ) -> Result<PromptDispatch> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(error("turn already running"));
        }
        let images = images
            .iter()
            .map(|img| ImageAttachment {
                data: img.data.to_owned(),
                mime_type: img.mime_type.to_owned(),
                path: None,
            })
            .collect();
        self.prompts.send((prompt.into(), images)).map_err(|_| {
            self.busy.store(false, Ordering::SeqCst);
            error("ranked session is closing")
        })?;
        Ok(PromptDispatch::Sent)
    }
    async fn interrupt(&self) -> Result<()> {
        if self.busy.load(Ordering::SeqCst) {
            self.cancel
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        Ok(())
    }
    async fn respond_approval(&self, id: &str, decision: ApprovalDecision) -> Result<()> {
        self.child()?.respond_approval(id, decision).await
    }
    async fn respond_ui_dialog(&self, id: &str, response: UiDialogResponse) -> Result<()> {
        self.child()?.respond_ui_dialog(id, response).await
    }
    async fn list_commands(&self) -> Result<Vec<SlashCommandInfo>> {
        self.child()?.list_commands().await
    }
    fn set_local_approval(&self, mode: ApprovalMode) -> bool {
        let child = self.active.child.read().unwrap();
        if child
            .as_ref()
            .is_some_and(|(c, _)| c.set_local_approval(mode))
        {
            let mut policy = self.approval_mode.write().unwrap();
            self.local_approval_revision.fetch_add(1, Ordering::Relaxed);
            *policy = mode;
            true
        } else {
            false
        }
    }
    fn prepare_approval_write(
        self: Arc<Self>,
        mode: ApprovalMode,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'static>> {
        let (revision, write) = self.stage_approval(mode);
        Box::pin(async move { self.finish_approval(mode, revision, write?).await })
    }
    async fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
        let (revision, write) = self.stage_approval(mode);
        self.finish_approval(mode, revision, write?).await
    }
    async fn set_model(&self, _: &str) -> Result<()> {
        Err(error("auto models are selected by defaults.ranking"))
    }
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        self.child()?.list_models().await
    }
    fn config_option_changes(&self) -> Option<watch::Receiver<u64>> {
        Some(self.active.changes.subscribe())
    }
    async fn config_options(&self) -> Result<Vec<serde_json::Value>> {
        let Ok(child) = self.child() else {
            return Ok(Vec::new());
        };
        Ok(child
            .config_options()
            .await?
            .into_iter()
            .filter(writable_option)
            .collect())
    }
    async fn live_config_options(&self) -> Result<Vec<serde_json::Value>> {
        let Ok(child) = self.child() else {
            return Ok(Vec::new());
        };
        // Our change feed is relayed asynchronously, so callers can't see a
        // child change that raced this read. Retry until the child is stable.
        let mut changes = child.config_option_changes();
        let mut options = Vec::new();
        for _ in 0..3 {
            if let Some(rx) = changes.as_mut() {
                rx.borrow_and_update();
            }
            options = child.live_config_options().await?;
            if !changes
                .as_ref()
                .is_some_and(|rx| rx.has_changed().unwrap_or(false))
            {
                break;
            }
        }
        Ok(options.into_iter().filter(writable_option).collect())
    }
    async fn prepare_option_target(&self, id: &str) -> Result<Option<Child>> {
        let child = self.child()?;
        if !child
            .config_options_for_write()
            .await?
            .iter()
            .any(|opt| opt["id"] == id && writable_option(opt))
        {
            return Err(error(format!("not a writable ranked option: {id}")));
        }
        Ok(Some(child))
    }
    async fn set_prepared_option(
        &self,
        target: Option<Child>,
        id: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        let current = self.child()?;
        if !target.is_some_and(|child| Arc::ptr_eq(&child, &current)) {
            return Err(error("ranked option target changed"));
        }
        current.set_config_option(id, value).await
    }
    async fn set_config_option(&self, id: &str, value: &serde_json::Value) -> Result<()> {
        self.set_prepared_option(self.prepare_option_target(id).await?, id, value)
            .await
    }
    fn current_thinking_level(&self) -> Option<ThinkingLevel> {
        self.child().ok().and_then(|c| c.current_thinking_level())
    }
    async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
        self.child()?.set_thinking_level(level).await
    }
    async fn available_thinking_levels(&self) -> Result<Vec<ThinkingLevel>> {
        self.child()?.available_thinking_levels().await
    }
    async fn steer(&self, prompt: &str) -> Result<()> {
        self.child()?.steer(prompt).await
    }
    async fn follow_up(&self, prompt: &str) -> Result<()> {
        self.child()?.follow_up(prompt).await
    }
    async fn clear_queued_messages(&self) -> Result<Vec<String>> {
        self.child()?.clear_queued_messages().await
    }
    async fn compact(&self, instructions: Option<&str>) -> Result<Option<String>> {
        self.child()?.compact(instructions).await
    }
    async fn set_session_name(&self, name: &str) -> Result<()> {
        self.child()?.set_session_name(name).await
    }
    async fn close(&self) -> Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        if self.close.send(tx).is_ok()
            && let Ok(result) = rx.await
        {
            return result.map_err(error);
        }
        if self.stopped.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(error("ranked worker exited without confirming shutdown"))
        }
    }
}

pub(crate) async fn start(
    config: &Config,
    factory: Arc<dyn DriverFactory>,
    compat: &PiCompatRegistry,
    opts: SessionStartOptions,
) -> Result<(Child, Events)> {
    if config.defaults.ranking.is_empty() {
        return Err(error("auto requires a nonempty defaults.ranking"));
    }
    let (tx, rx) = mpsc::unbounded_channel();
    let mut config = config.clone();
    config.pi_compat.ts_bridge = hux_core::TsBridgeMode::Off;
    let approval_mode = Arc::new(RwLock::new(opts.approval));
    let resume = opts.resume_native_id.as_deref().and_then(Cursor::decode);
    let transcript = opts
        .resume_transcript
        .clone()
        .filter(|t| !t.trim().is_empty());
    let mut chain = Chain {
        approval_mode: approval_mode.clone(),
        account_ranking: config.defaults.ranking.iter().any(|entry| {
            config.provider(&entry.provider).is_ok_and(|cfg| {
                cfg.env.contains_key("CLAUDE_CONFIG_DIR") || cfg.env.contains_key("CODEX_HOME")
            })
        }),
        config,
        factory,
        compat: compat.clone(),
        opts,
        index: 0,
        turn_start: 0,
        current: None,
        resume,
        transcript,
        needs_replay: false,
        unproven_resume: false,
        tx,
    };
    let initial = chain.open().await?;
    let active = Arc::new(Active {
        child: RwLock::new(None),
        changes: watch::channel(0).0,
        forwarder: Default::default(),
    });
    active.replace(Some((
        initial.0.clone(),
        chain.current.clone().unwrap_or_default(),
    )));
    let busy = Arc::new(AtomicBool::new(false));
    let (prompts, mut requests) = mpsc::unbounded_channel::<Turn>();
    let (cancel, mut cancelled) = watch::channel(0);
    let (close, mut closing) = mpsc::unbounded_channel::<CloseReply>();
    let stopped = Arc::new(AtomicBool::new(false));
    let session = AutoSession {
        local_approval_revision: AtomicU64::new(0),
        active: active.clone(),
        approval_mode,
        busy: busy.clone(),
        prompts,
        cancel,
        close,
        stopped: stopped.clone(),
    };
    tokio::spawn(async move {
        let mut child = Some((initial.0, Some(initial.1)));
        let mut history = String::new();
        // Work streamed by a turn the child started itself (a monitor wake),
        // and the failure that ended it, held back until the turn settles.
        let mut bg_work = String::new();
        let mut bg_failure: Option<String> = None;
        let mut reply = loop {
            // Only the TUI continuously drains events. Leave headless and ACP
            // children in request/response mode so wakes can't leak into prompts.
            let (prompt, images) = tokio::select! {
                biased;
                req = closing.recv() => break req,
                p = requests.recv() => match p { Some(p) => p, None => break None },
                event = async {
                    match child.as_mut() {
                        Some((_, Some(rx))) => rx.recv().await,
                        _ => std::future::pending().await,
                    }
                }, if chain.opts.emit_unsolicited_events => {
                    match event {
                        Some(RuntimeEvent::SessionStarted { .. }) => {
                            if let Some((driver, _)) = &child {
                                chain.report_child(driver);
                            }
                        }
                        Some(RuntimeEvent::TurnCompleted { .. }) => {} // no requested turn
                        Some(RuntimeEvent::BackgroundTurnCompleted { stop_reason: StopReason::Error, .. })
                            if bg_failure.is_some() =>
                        {
                            // The child gave up on its own wake: hand the turn to the
                            // next ranked entry instead of leaving the session stalled.
                            let failure = bg_failure.take().unwrap_or_default();
                            chain.begin_turn();
                            let outcome = tokio::select! { biased;
                                req = closing.recv() => break req,
                                res = hand_off_background(&mut chain, &active, &mut child, &history, &failure, &mut bg_work) => res,
                            };
                            let (stop_reason, usage) = outcome.unwrap_or_else(|e| {
                                let _ = chain.tx.send(RuntimeEvent::Error {
                                    message: e.to_string(),
                                    fatal: true,
                                });
                                (StopReason::Error, None)
                            });
                            flush_background(&mut history, &mut bg_work);
                            let _ = chain.tx.send(RuntimeEvent::BackgroundTurnCompleted { stop_reason, usage });
                        }
                        Some(evt) => {
                            if !chain.account_ranking && let Some(failure) = failover_reason(&evt) {
                                // Hold it back: a failed wake hands off rather than erroring.
                                if let Some(earlier) = bg_failure.replace(failure) {
                                    let _ = chain.tx.send(RuntimeEvent::Error { message: earlier, fatal: false });
                                }
                                continue;
                            }
                            if let Some(message) = bg_failure.take() {
                                // The turn carried on (or ended some other way); surface it as-is.
                                let _ = chain.tx.send(RuntimeEvent::Error { message, fatal: false });
                            }
                            record_work(&mut bg_work, &evt);
                            if matches!(evt, RuntimeEvent::BackgroundTurnCompleted { .. }) {
                                flush_background(&mut history, &mut bg_work);
                            }
                            let _ = chain.tx.send(evt);
                        }
                        None => {
                            if let Some(message) = bg_failure.take() {
                                let _ = chain.tx.send(RuntimeEvent::Error { message, fatal: false });
                            }
                            flush_background(&mut history, &mut bg_work);
                            chain.clear_monitors();
                            let _ = chain.tx.send(RuntimeEvent::BackgroundTurnCompleted {
                                stop_reason: StopReason::TransportLost,
                                usage: None,
                            });
                            if retire(&active, &mut child).await.is_err() {
                                break closing.recv().await;
                            }
                            chain.notice("Provider exited; will reconnect on the next prompt".into());
                        }
                    }
                    continue;
                }
            };
            if let Some(message) = bg_failure.take() {
                let _ = chain.tx.send(RuntimeEvent::Error {
                    message,
                    fatal: false,
                });
            }
            flush_background(&mut history, &mut bg_work);
            // A failing turn may wrap around to earlier entries, but never back
            // to the one it started on.
            chain.begin_turn();
            let mut work = String::new();
            let outcome = tokio::select! { biased;
                req = closing.recv() => break req,
                _ = cancelled.changed() => None,
                res = run_turn(&mut chain, &active, &mut child, &history, &prompt, &images, &mut work) => Some(res),
            };
            let interrupted = outcome.is_none();
            let (mut reason, usage) = outcome
                .unwrap_or(Ok((StopReason::Cancelled, None)))
                .unwrap_or_else(|e| {
                    let _ = chain.tx.send(RuntimeEvent::Error {
                        message: e.to_string(),
                        fatal: true,
                    });
                    (StopReason::Error, None)
                });
            // Like T3 Code's interruptTurn: abort the turn on the same child and
            // keep its native session. Retire only a child that won't settle.
            if interrupted && !settle_interrupted(&chain, &mut child, &mut work).await {
                chain.clear_monitors();
                if let Err(err) = retire(&active, &mut child).await {
                    let _ = chain.tx.send(RuntimeEvent::Error {
                        message: err.to_string(),
                        fatal: true,
                    });
                    reason = StopReason::Error;
                }
            }
            append_tail(&mut history, "\nUser: ");
            append_tail(&mut history, &prompt);
            append_tail(&mut history, "\nAssistant: ");
            append_tail(&mut history, &work);
            cancelled.borrow_and_update();
            let retiring = child.as_ref().is_some_and(|(_, events)| events.is_none());
            if retiring {
                requests.close();
            }
            busy.store(false, Ordering::SeqCst);
            let _ = chain.tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: reason,
                usage,
            });
            if retiring {
                break closing.recv().await;
            }
        };
        // An abandoned turn may still emit events. Keep the child owned solely
        // for cleanup; never consume its stream on behalf of another prompt.
        requests.close();
        if busy.swap(false, Ordering::SeqCst) {
            let _ = chain.tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                usage: None,
            });
        }
        loop {
            let result = retire(&active, &mut child).await.map_err(|e| e.to_string());
            let success = result.is_ok();
            if success {
                stopped.store(true, Ordering::Release);
            }
            if let Some(tx) = reply.take() {
                let _ = tx.send(result);
            }
            if success {
                break;
            }
            reply = closing.recv().await;
            if reply.is_none() {
                break;
            }
        }
    });
    Ok((Arc::new(session), rx))
}

/// Abort the child's running turn and consume its events through its own
/// completion, so nothing from the aborted turn leaks into the next prompt.
async fn settle_interrupted(
    chain: &Chain,
    child: &mut Option<RankedChild>,
    work: &mut String,
) -> bool {
    let Some((driver, Some(events))) = child.as_mut() else {
        return false;
    };
    if !matches!(
        tokio::time::timeout(Duration::from_secs(5), driver.interrupt()).await,
        Ok(Ok(()))
    ) {
        return false;
    }
    let drain = async {
        while let Some(event) = events.recv().await {
            match event {
                RuntimeEvent::TurnCompleted { .. } => return true,
                RuntimeEvent::SessionStarted { .. } => chain.report_child(driver),
                RuntimeEvent::Error { fatal: true, .. } => return false,
                event => {
                    if let RuntimeEvent::TextDelta { text } = &event {
                        append_tail(work, text);
                    }
                    let _ = chain.tx.send(event);
                }
            }
        }
        false
    };
    tokio::time::timeout(Duration::from_secs(10), drain)
        .await
        .unwrap_or(false)
}

async fn retire(active: &Active, child: &mut Option<RankedChild>) -> Result<()> {
    if let Some((driver, events)) = child.as_mut() {
        if events.is_some() {
            // Keep a private handle for cleanup, but no longer delegate calls to it.
            active.replace(None);
            drop(events.take());
        }
        driver.close().await?;
        *child = None;
    }
    Ok(())
}

type Outcome = (StopReason, Option<hux_core::UsageStats>);
async fn run_turn(
    chain: &mut Chain,
    active: &Active,
    child: &mut Option<RankedChild>,
    history: &str,
    prompt: &str,
    images: &[ImageAttachment],
    work: &mut String,
) -> Result<Outcome> {
    loop {
        if child.is_none() {
            let pair = chain.open().await?;
            active.replace(Some((
                pair.0.clone(),
                chain.current.clone().unwrap_or_default(),
            )));
            *child = Some((pair.0, Some(pair.1)));
        }
        let body = if std::mem::take(&mut chain.needs_replay) {
            let earlier = chain
                .transcript
                .as_deref()
                .map_or(String::new(), |t| format!("{t}\n\n"));
            if history.is_empty() && work.is_empty() {
                format!("{earlier}{prompt}")
            } else {
                format!(
                    "{earlier}<hux_handoff>\nPrior conversation:\n{history}\nPartial work on the current request:\n{work}\n</hux_handoff>\nContinue the request below. Verify the workspace and tool effects before acting; do not repeat completed actions.\n\n{prompt}"
                )
            }
        } else {
            prompt.to_owned()
        };
        let (driver, events) = child.as_mut().unwrap();
        let events = events
            .as_mut()
            .ok_or_else(|| error("ranked child is retiring"))?;
        let provider = driver.provider_name().to_owned();
        // Antigravity ACP can deliver the quota rejection as an ordinary
        // message chunk followed by a *successful* end_turn (no RPC error).
        // Match only the standalone vendor banner at the end of the stream,
        // never arbitrary assistant prose mentioning quota.
        let mut text_tail = String::new();
        let mut pre_events = std::collections::VecDeque::new();
        let mut activity = false;
        let mut outage = None;
        let send_result = {
            let send_fut = async {
                if images.is_empty() {
                    driver.send_prompt(&body).await
                } else {
                    let refs = hux_core::driver::prompt_image_refs(images);
                    driver
                        .dispatch_registered_with_images(&body, &refs, None)
                        .await
                        .map(|_| ())
                }
            };
            tokio::pin!(send_fut);
            let mut events_open = true;
            loop {
                tokio::select! {
                    biased;
                    res = &mut send_fut => break res,
                    maybe_evt = events.recv(), if events_open => match maybe_evt {
                        Some(evt @ (RuntimeEvent::ApprovalRequested(_) | RuntimeEvent::UiDialogRequested(_))) => {
                            activity = true;
                            let _ = chain.tx.send(evt);
                        }
                        Some(evt) => pre_events.push_back(evt),
                        None => events_open = false,
                    }
                }
            }
        };
        let failure = match send_result {
            Err(e) if chain.account_ranking => {
                // Dispatch may have succeeded even if the acknowledgement was lost.
                chain.clear_monitors();
                retire(active, child).await?;
                return Err(e);
            }
            Err(e)
                if chain.unproven_resume
                    || matches!(e, CoreError::ProcessExited { .. })
                    || unavailable(&e.to_string()) =>
            {
                e.to_string()
            }
            Err(e) => return Err(e),
            Ok(()) => loop {
                let next_event = match pre_events.pop_front() {
                    Some(evt) => Some(evt),
                    None => events.recv().await,
                };
                let Some(event) = next_event else {
                    if chain.account_ranking {
                        chain.clear_monitors();
                        retire(active, child).await?;
                        return Err(error(format!(
                            "{provider} disconnected; check tool effects before retrying"
                        )));
                    }
                    break "provider closed its event stream".into();
                };
                match &event {
                    RuntimeEvent::TurnCompleted { stop_reason, usage } => {
                        if let Some(message) = outage.take() {
                            if !activity && matches!(stop_reason, StopReason::Error) {
                                break message;
                            }
                            let _ = chain.tx.send(RuntimeEvent::Error {
                                message,
                                fatal: false,
                            });
                        }
                        if !chain.account_ranking
                            && matches!(stop_reason, StopReason::EndTurn | StopReason::Error)
                            && chain.config.provider(&provider)?.driver == hux_core::DriverKind::Acp
                            && let Some(banner) = antigravity_quota_banner(&text_tail)
                        {
                            break banner.to_owned();
                        }
                        chain.unproven_resume = false;
                        if !matches!(stop_reason, StopReason::Error)
                            && let Some(ref cur) = chain.current
                        {
                            chain.clear_cooldown(cur);
                        }
                        return Ok((stop_reason.clone(), usage.clone()));
                    }
                    RuntimeEvent::SessionStarted { .. } => {
                        chain.report_child(driver);
                        continue;
                    }
                    _ => (),
                }
                if chain.account_ranking {
                    // Require a settled, unambiguous service outage. Never replay
                    // partial work, a quota/auth rejection or an uncertain exit.
                    match &event {
                        RuntimeEvent::Error {
                            message,
                            fatal: false,
                        } if !activity
                            && outage.is_none()
                            && matches!(
                                message.trim().to_ascii_lowercase().as_str(),
                                "overloaded"
                                    | "service unavailable"
                                    | "503 service unavailable"
                                    | "502 bad gateway"
                                    | "504 gateway timeout"
                            ) =>
                        {
                            outage = Some(message.clone());
                            continue;
                        }
                        RuntimeEvent::Usage(_) | RuntimeEvent::Notice { .. } => (),
                        _ => activity = true,
                    }
                } else if let Some(failure) = failover_reason(&event) {
                    break failure;
                }
                if let RuntimeEvent::TextDelta { text } = &event {
                    append_tail(&mut text_tail, text);
                }
                record_work(work, &event);
                let _ = chain.tx.send(event);
            },
        };
        chain.clear_monitors();
        retire(active, child).await?;
        if std::mem::take(&mut chain.unproven_resume) && !chain.account_ranking {
            // The native session couldn't be reattached after all: start the
            // same ranked entry fresh and replay the conversation into it.
            chain.notice(format!("Auto could not resume {provider}: {failure}"));
            continue;
        }
        if let Some(ref cur) = chain.current {
            chain.record_cooldown(cur, &failure);
        }
        if !chain.advance() {
            return Err(error(format!(
                "auto ranking exhausted after {provider}: {failure}"
            )));
        }
        chain.notice(format!("Auto handoff from {provider}: {failure}"));
    }
}

/// Fold a background turn's work into the handoff history.
fn flush_background(history: &mut String, work: &mut String) {
    if !work.is_empty() {
        append_tail(history, "\nAssistant: ");
        append_tail(history, work);
        work.clear();
    }
}

/// The child's own wake failed: retire it and continue on the next ranked entry.
async fn hand_off_background(
    chain: &mut Chain,
    active: &Active,
    child: &mut Option<RankedChild>,
    history: &str,
    failure: &str,
    work: &mut String,
) -> Result<Outcome> {
    let provider = child.as_ref().map_or_else(
        || "provider".to_owned(),
        |(driver, _)| driver.provider_name().to_owned(),
    );
    chain.clear_monitors();
    retire(active, child).await?;
    // A wake proves a resumed session reattached; this is an ordinary failure.
    chain.unproven_resume = false;
    if let Some(ref cur) = chain.current {
        chain.record_cooldown(cur, failure);
    }
    if !chain.advance() {
        return Err(error(format!(
            "auto ranking exhausted after {provider}: {failure}"
        )));
    }
    chain.notice(format!("Auto handoff from {provider}: {failure}"));
    run_turn(
        chain,
        active,
        child,
        history,
        BACKGROUND_CONTINUE,
        &[],
        work,
    )
    .await
}
