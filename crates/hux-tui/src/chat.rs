//! Projection of the live TUI conversation into the structured `chat.snapshot` model.
//!
//! [`ChatPublisher`] watches [`AppState`] once per event-loop iteration and maintains a
//! monotonic revision, a per-item revision map (so viewers can fetch deltas) and an epoch that
//! changes whenever item indices stop being comparable (`/new`, `/resume`, provider switch,
//! process restart). Actions are applied in `lib.rs` because they reuse the TUI's own handlers.

use std::time::{SystemTime, UNIX_EPOCH};

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use hux_core::chat::{
    ActionLedger, CHAT_PROTOCOL, CHAT_SCHEMA, ChatCapabilities, ChatCommand, ChatCommandArgs,
    ChatControls, ChatError, ChatErrorReason, ChatHistoryWindow, ChatImageRef, ChatItem,
    ChatItemBody, ChatModelControls, ChatModelOption, ChatModelSwitch, ChatNoticeLevel,
    ChatPending, ChatPendingApproval, ChatPendingDialog, ChatPhase, ChatQueue,
    ChatQueuedAgentMessage, ChatSessionInfo, ChatSnapshot, ChatSnapshotParams, ChatStatus,
    ChatSubagent, ChatThinkingControls, ChatUsage, MAX_ITEM_TEXT_BYTES, MAX_SNAPSHOT_ITEM_BYTES,
    bound_json, normalize_edit, truncate_head, truncate_tail,
};

use hux_core::ModelInfo;

use crate::app::{
    AppState, NoticeLevel, SlashCommand, SubagentEntry, TranscriptItem, parse_slash_command,
};
use crate::menu::{SLASH_COMMANDS, all_model_items};
use crate::chat_images::ThumbnailCache;

/// Everything in a snapshot except the transcript items; compared each iteration to detect
/// metadata changes.
#[derive(Debug, Clone, PartialEq)]
struct ChatMeta {
    status: ChatStatus,
    session: ChatSessionInfo,
    usage: ChatUsage,
    queue: ChatQueue,
    pending: ChatPending,
    subagents: Vec<ChatSubagent>,
    capabilities: ChatCapabilities,
}

/// Revision bookkeeping for the live conversation API.
#[derive(Debug)]
pub struct ChatPublisher {
    instance: String,
    epoch_seq: u64,
    epoch: String,
    /// Session, transcript clears, and whether the conversation view is showing.
    epoch_key: Option<(String, u64, bool)>,
    /// Revision at which the current epoch began; deltas need `since_revision >= this`.
    epoch_start_revision: u64,
    revision: u64,
    turn: u64,
    was_busy: bool,
    /// Snapshot revision at which each transcript index last changed.
    item_revs: Vec<u64>,
    /// Transcript-internal revision last seen per index.
    seen: Vec<u64>,
    meta: Option<ChatMeta>,
    /// Runtime facts the controls depend on that live outside [`AppState`].
    hints: ControlHints,
    controls_key: Option<u64>,
    controls: Option<ChatControls>,
    pub ledger: ActionLedger,
    /// Whether the live driver takes image prompts; set by the caller before [`Self::sync`].
    pub image_prompts: bool,
    thumbnails: std::sync::Mutex<ThumbnailCache>,
}

/// Runtime-owned inputs to [`ChatControls`], refreshed by the event loop.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ControlHints {
    /// Provider-native slash commands are executable (Pi RPC driver).
    pub native_commands: bool,
    pub discovering: Vec<String>,
    pub unavailable: Vec<String>,
}

impl Default for ChatPublisher {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatPublisher {
    #[must_use]
    pub fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        // Seed from wall-clock microseconds so revisions keep increasing across hux restarts
        // that resume the same session: a cached `since_revision` can never look current.
        let seed = u64::try_from(now.as_micros()).unwrap_or(u64::MAX / 2);
        let instance = format!("{:x}{:x}", std::process::id(), now.subsec_nanos());
        Self {
            instance,
            epoch_seq: 0,
            epoch: String::new(),
            epoch_key: None,
            epoch_start_revision: seed,
            revision: seed,
            turn: 0,
            was_busy: false,
            item_revs: Vec::new(),
            seen: Vec::new(),
            meta: None,
            hints: ControlHints::default(),
            controls_key: None,
            controls: None,
            ledger: ActionLedger::default(),
            image_prompts: false,
            thumbnails: std::sync::Mutex::default(),
        }
    }

    #[must_use]
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub fn turn(&self) -> u64 {
        self.turn
    }

    /// Update runtime-owned control inputs; picked up by the next [`Self::sync`].
    pub fn set_hints(&mut self, hints: ControlHints) {
        self.hints = hints;
    }

    /// Runtime-owned control inputs last set by the event loop.
    #[must_use]
    pub fn hints(&self) -> &ControlHints {
        &self.hints
    }

    /// Current controls (rebuilt by [`Self::sync`]).
    #[must_use]
    pub fn controls(&self, state: &AppState) -> ChatControls {
        self.controls
            .clone()
            .unwrap_or_else(|| build_controls(state, &self.hints))
    }

    /// Observe `state`; returns `true` when the revision advanced.
    pub fn sync(&mut self, state: &AppState) -> bool {
        let mut changed = false;
        let items = state.visible_items();
        let key = (
            state.session_id.clone(),
            items.clears(),
            state.shown_conversation().is_some(),
        );
        if self.epoch_key.as_ref() != Some(&key) {
            self.epoch_seq += 1;
            self.epoch = format!("{}-{}", self.instance, self.epoch_seq);
            self.epoch_key = Some(key);
            self.item_revs.clear();
            self.seen.clear();
            self.meta = None;
            self.controls = None;
            self.controls_key = None;
            self.revision += 1;
            self.epoch_start_revision = self.revision;
            changed = true;
        }

        let busy = state.streaming || state.running_bash;
        if busy && !self.was_busy {
            self.turn += 1;
        }
        self.was_busy = busy;

        let revs = items.revisions();
        if self.seen.len() > revs.len() {
            // Transcript shrank without a clear: indices are no longer comparable.
            self.seen.truncate(revs.len());
            self.item_revs.truncate(revs.len());
        }
        let mut dirty = Vec::new();
        for (i, rev) in revs.iter().enumerate() {
            if self.seen.get(i) != Some(rev) {
                dirty.push(i);
            }
        }

        let meta = build_meta(state, self.image_prompts);
        let meta_changed = self.meta.as_ref() != Some(&meta);

        // Rebuild controls only when their inputs changed (cheap hash per loop iteration).
        let key = controls_key(state, &self.hints);
        let mut new_controls = None;
        if self.controls_key != Some(key) {
            self.controls_key = Some(key);
            let built = build_controls(state, &self.hints);
            let same = self.controls.as_ref().is_some_and(|c| {
                c.model == built.model
                    && c.thinking == built.thinking
                    && c.commands == built.commands
            });
            if !same {
                new_controls = Some(built);
            }
        }
        let controls_changed = new_controls.is_some();

        if !dirty.is_empty() || meta_changed || changed || controls_changed {
            if !changed {
                self.revision += 1;
            }
            let rev = self.revision;
            if let Some(mut controls) = new_controls {
                controls.rev = rev;
                self.controls = Some(controls);
            }
            for i in dirty {
                if i < self.seen.len() {
                    self.seen[i] = revs[i];
                    self.item_revs[i] = rev;
                } else {
                    self.seen.push(revs[i]);
                    self.item_revs.push(rev);
                }
            }
            self.meta = Some(meta);
            return true;
        }
        false
    }

    /// Build the `chat.snapshot` result. Call [`Self::sync`] first.
    pub fn snapshot(
        &self,
        state: &AppState,
        pane_id: &str,
        params: &ChatSnapshotParams,
    ) -> Result<ChatSnapshot, ChatError> {
        if let Some(expected) = params.session_id.as_deref()
            && expected != state.session_id
        {
            return Err(ChatError::new(
                ChatErrorReason::StaleSession,
                format!("live session is {}", state.session_id),
            ));
        }
        let meta = self
            .meta
            .clone()
            .unwrap_or_else(|| build_meta(state, self.image_prompts));
        let total = state.visible_items().len();
        let same_epoch = params.epoch.as_deref() == Some(self.epoch.as_str());
        let limit = params.effective_limit();

        let mut snapshot = ChatSnapshot {
            protocol: CHAT_PROTOCOL,
            schema: CHAT_SCHEMA,
            pane_id: pane_id.to_owned(),
            session_id: state.session_id.clone(),
            epoch: self.epoch.clone(),
            revision: self.revision,
            full: true,
            unchanged: false,
            conversation: state.shown_conversation().is_some(),
            turn: self.turn,
            status: meta.status,
            session: meta.session,
            usage: meta.usage,
            history: ChatHistoryWindow {
                total: total as u64,
                start: 0,
                end: total as u64,
            },
            items: Vec::new(),
            queue: meta.queue,
            pending: meta.pending,
            subagents: meta.subagents,
            capabilities: meta.capabilities,
            controls: None,
        };
        let controls = self.controls(state);

        if same_epoch
            && params.before_index.is_none()
            && let Some(since) = params.since_revision
            && since >= self.epoch_start_revision
            && since <= self.revision
        {
            if controls.rev > since {
                snapshot.controls = Some(controls.clone());
            }
            if since == self.revision {
                snapshot.full = false;
                snapshot.unchanged = true;
                snapshot.history.start = total as u64;
                return Ok(snapshot);
            }
            let changed: Vec<usize> = self
                .item_revs
                .iter()
                .enumerate()
                .filter(|(_, r)| **r > since)
                .map(|(i, _)| i)
                .collect();
            if changed.len() <= limit
                && let Some(items) = self.collect(state, changed.iter().copied())
            {
                snapshot.full = false;
                snapshot.history.start = changed.first().map_or(total, |i| *i) as u64;
                snapshot.items = items;
                return Ok(snapshot);
            }
        }

        let end = params.before_index.map_or(total, |b| {
            usize::try_from(b).unwrap_or(usize::MAX).min(total)
        });
        let mut start = end.saturating_sub(limit);
        // Respect the reply budget: keep the newest items that fit.
        let mut budget = MAX_SNAPSHOT_ITEM_BYTES;
        let mut items = Vec::new();
        for i in (start..end).rev() {
            let item = self.item(state, i);
            let size = serde_json::to_vec(&item).map_or(0, |v| v.len());
            if size > budget && !items.is_empty() {
                start = i + 1;
                break;
            }
            budget = budget.saturating_sub(size);
            items.push(item);
        }
        items.reverse();
        snapshot.history.start = start as u64;
        snapshot.history.end = end as u64;
        snapshot.items = items;
        snapshot.controls = Some(controls);
        Ok(snapshot)
    }

    /// Project the given indices, or `None` when they exceed the reply budget.
    fn collect(
        &self,
        state: &AppState,
        indices: impl Iterator<Item = usize>,
    ) -> Option<Vec<ChatItem>> {
        let mut budget = MAX_SNAPSHOT_ITEM_BYTES;
        let mut out = Vec::new();
        for i in indices {
            let item = self.item(state, i);
            let size = serde_json::to_vec(&item).map_or(0, |v| v.len());
            budget = budget.checked_sub(size)?;
            out.push(item);
        }
        Some(out)
    }

    fn item(&self, state: &AppState, index: usize) -> ChatItem {
        let shown = state.visible_items();
        let mut body = project_item(&shown[index]);
        let mut thumbs = self
            .thumbnails
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (&mut body, &shown[index]) {
            (ChatItemBody::User { images, .. }, _) => {
                if let Some(user) = shown.images(index) {
                    *images = thumbs.refs(&user.images, &user.names);
                } else if let Some(restored) = shown.restored_images(index) {
                    *images = restored.to_vec();
                }
            }
            (
                ChatItemBody::Tool { images, .. },
                TranscriptItem::Tool {
                    images: sources, ..
                },
            ) => {
                if sources.is_empty()
                    && let Some(restored) = shown.restored_images(index)
                {
                    *images = restored.to_vec();
                } else {
                    *images = thumbs.refs(sources, &[]);
                }
            }
            _ => {}
        }
        ChatItem {
            sent_at: state.shown_conversation().and_then(|_| shown.sent_at(index)),
            index: index as u64,
            rev: self.item_revs.get(index).copied().unwrap_or(self.revision),
            body,
        }
    }
}

fn subagent(entry: &SubagentEntry) -> ChatSubagent {
    ChatSubagent {
        pane_id: entry.pane_id.clone(),
        title: entry.title.clone(),
        provider: entry.provider.clone(),
        model: entry.model.clone(),
        worktree: entry.worktree.clone(),
        branch: entry.branch.clone(),
        status: entry.status.clone(),
    }
}

fn build_meta(state: &AppState, image_prompts: bool) -> ChatMeta {
    let phase = if state.provider_exited && !state.streaming {
        ChatPhase::Exited
    } else if state.is_blocked() {
        ChatPhase::Blocked
    } else if state.streaming || state.running_bash || state.presenting() {
        ChatPhase::Working
    } else {
        ChatPhase::Idle
    };
    let t = &state.telemetry;
    ChatMeta {
        status: ChatStatus {
            activity: state.status_badges.get("claude-retry").cloned().or_else(|| {
                state.shown_conversation().and_then(|c| c.activity_label()).map(str::to_owned)
            }),
            phase,
            streaming: state.streaming,
            running_bash: state.running_bash,
            rate_limited: state.rate_limit_blocked,
            background_turn: state.background_turn && !state.provider_exited && !state.streaming,
            monitors: hux_core::events::MONITOR_KEYS.iter()
                .filter(|_| !state.provider_exited)
                .filter_map(|key| state.status_badges.get(*key))
                .map(|text| {
                    let (text, clipped) = truncate_head(text, 512);
                    let mut line = text.replace(char::is_control, " ");
                    if clipped { line.push('…'); }
                    line
                })
                .collect(),
        },
        session: ChatSessionInfo {
            title: state.session_name.clone(),
            provider: state.provider.clone(),
            model: state.model.clone(),
            thinking_level: state.thinking_level.to_string(),
            approval_mode: state.approval.as_str().to_owned(),
            cwd: state.cwd.display().to_string(),
            git_branch: state.git_branch.clone(),
        },
        usage: ChatUsage {
            input_tokens: t.total_input,
            output_tokens: t.total_output,
            cache_read_tokens: t.total_cache_read,
            cache_write_tokens: t.total_cache_write,
            cost_usd: t.total_cost_usd,
            context_tokens: t.last_context_tokens,
            context_window: t.context_window,
        },
        queue: ChatQueue {
            steering: state.queued_steering.clone(),
            follow_ups: state
                .queued_followups
                .iter()
                .map(crate::app::QueuedFollowUp::label)
                .collect(),
            follow_up_images: if state.queued_followups.iter().any(crate::app::QueuedFollowUp::has_images) {
                state
                    .queued_followups
                    .iter()
                    .map(|f| u32::try_from(f.image_count()).unwrap_or(u32::MAX))
                    .collect()
            } else {
                Vec::new()
            },
            agent_messages: state
                .queued_agent_messages
                .iter()
                .map(|m| ChatQueuedAgentMessage {
                    from: m.from.clone(),
                    body: m.body.clone(),
                })
                .collect(),
        },
        pending: ChatPending {
            approval: state
                .pending_approval
                .as_ref()
                .map(ChatPendingApproval::from),
            dialog: state
                .pending_dialog
                .as_ref()
                .map(|d| ChatPendingDialog::from(&d.request)),
        },
        subagents: state.subagents.iter().map(subagent).collect(),
        capabilities: ChatCapabilities {
            submit: true,
            cancel: state.streaming || state.running_bash,
            steer: state.streaming,
            approvals: state.pending_approval.is_some(),
            dialogs: state.pending_dialog.is_some(),
            set_model: true,
            set_thinking: true,
            commands: true,
            images: image_prompts,
            queue_images: image_prompts,
            directories: true,
        },
    }
}

/// Built-in commands a remote viewer may run: `(name, args, idle_only)`. Everything else in
/// [`SLASH_COMMANDS`] (settings, theme, approval, quit, copy, resume, fork, mcp, provider) is
/// TUI-local, changes permissions or spawns processes, and is rejected as `unsupported_command`.
const REMOTE_BUILTINS: &[(&str, ChatCommandArgs, bool)] = &[
    ("model", ChatCommandArgs::Required, true),
    ("thinking", ChatCommandArgs::Required, false),
    ("handoff", ChatCommandArgs::Required, true),
    ("compact", ChatCommandArgs::Optional, true),
    ("new", ChatCommandArgs::None, true),
    ("name", ChatCommandArgs::Optional, false),
    ("session", ChatCommandArgs::None, false),
    ("providers", ChatCommandArgs::None, false),
    ("subagents", ChatCommandArgs::None, false),
    ("skills", ChatCommandArgs::None, false),
    ("reload", ChatCommandArgs::None, true),
    ("hotkeys", ChatCommandArgs::None, false),
    ("conversation", ChatCommandArgs::Optional, false),
    ("details", ChatCommandArgs::None, false),
];

/// Extra remote-only aliases (`/stats` reads better in a native palette).
fn extra_aliases(name: &str) -> &'static [&'static str] {
    match name {
        "session" => &["stats"],
        "hotkeys" => &["help"],
        _ => &[],
    }
}

/// Commands advertised in `controls.commands`, in palette order.
#[must_use]
pub fn remote_commands(state: &AppState, hints: &ControlHints) -> Vec<ChatCommand> {
    let mut out = Vec::new();
    for (name, args, idle_only) in REMOTE_BUILTINS {
        if *name == "details" && state.conversation.is_none() {
            continue;
        }
        let spec = SLASH_COMMANDS.iter().find(|s| s.name == *name);
        let mut aliases: Vec<String> = spec
            .map(|s| s.aliases.iter().map(|a| (*a).to_owned()).collect())
            .unwrap_or_default();
        for extra in extra_aliases(name) {
            if !aliases.iter().any(|a| a == extra) {
                aliases.push((*extra).to_owned());
            }
        }
        out.push(ChatCommand {
            name: (*name).to_owned(),
            aliases,
            description: spec.map(|s| s.description.to_owned()),
            args: *args,
            arg_hint: spec.and_then(|s| s.arg_hint).map(str::to_owned),
            source: "builtin".to_owned(),
            idle_only: *idle_only,
        });
    }
    for item in &state.dynamic_commands {
        let source = match item.badge.as_deref() {
            Some("[prompt]") => "prompt",
            Some("[skill]") => "skill",
            Some("[ext]") => "extension",
            _ if hints.native_commands => "provider",
            _ => continue,
        };
        // Names the TUI parses as a builtin never reach the dynamic handler.
        if item.value.is_empty()
            || item
                .value
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            || !matches!(
                parse_slash_command(&format!("/{}", item.value)),
                Some(SlashCommand::Custom { .. })
            )
            || out.iter().any(|c| c.name.eq_ignore_ascii_case(&item.value))
        {
            continue;
        }
        out.push(ChatCommand {
            name: item.value.clone(),
            aliases: Vec::new(),
            description: item.description.clone(),
            args: ChatCommandArgs::Optional,
            arg_hint: None,
            source: source.to_owned(),
            idle_only: true,
        });
    }
    out
}

/// Find an advertised command by name or alias (case-insensitive).
#[must_use]
pub fn find_command<'a>(commands: &'a [ChatCommand], name: &str) -> Option<&'a ChatCommand> {
    commands.iter().find(|c| {
        c.name.eq_ignore_ascii_case(name) || c.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))
    })
}

/// Catalog entry behind a picker value (`<provider>:<model id>`).
fn lookup<'a>(
    catalog: &'a BTreeMap<String, Vec<ModelInfo>>,
    value: &str,
) -> Option<(String, &'a ModelInfo)> {
    let (p, id) = value.split_once(':')?;
    let info = catalog.get(p)?.iter().find(|m| m.id == id)?;
    Some((p.to_owned(), info))
}

fn model_controls(state: &AppState, hints: &ControlHints) -> ChatModelControls {
    let (provider, model) = crate::active_concrete_target(state);
    let catalog = crate::model_catalog(state);
    let items = all_model_items(
        &state.cached_providers,
        &catalog,
        provider.as_deref(),
        model.as_deref(),
    );
    let mut current = None;
    let options: Vec<ChatModelOption> = items
        .into_iter()
        .filter_map(|item| {
            let (p, info) = lookup(&catalog, &item.value)?;
            if item.is_active {
                current = Some(item.value.clone());
            }
            let group = info
                .provider
                .clone()
                .or_else(|| info.id.split_once('/').map(|(g, _)| g.to_owned()));
            Some(ChatModelOption {
                switch: if provider.as_deref() == Some(p.as_str()) && state.provider != "auto" {
                    ChatModelSwitch::InPlace
                } else {
                    ChatModelSwitch::Handoff
                },
                value: item.value,
                label: item.label,
                name: info.name.clone(),
                provider: p,
                group,
                context_window: info.context_window,
                supports_reasoning: info.supports_reasoning,
                active: item.is_active,
            })
        })
        .collect();
    if current.is_none()
        && let (Some(p), Some(m)) = (&provider, &model)
    {
        current = Some(format!("{p}:{m}"));
    }
    ChatModelControls {
        current,
        provider,
        discovering: hints.discovering.clone(),
        unavailable: hints.unavailable.clone(),
        options,
    }
}

/// Build the discoverable picker choices from cached state only (never awaits a driver).
#[must_use]
pub fn build_controls(state: &AppState, hints: &ControlHints) -> ChatControls {
    ChatControls {
        rev: 0,
        model: model_controls(state, hints),
        thinking: ChatThinkingControls {
            current: state.thinking_level.as_str().to_owned(),
            levels: state
                .available_thinking_levels
                .iter()
                .map(|l| l.as_str().to_owned())
                .collect(),
        },
        commands: remote_commands(state, hints),
    }
}

fn hash_models(h: &mut impl Hasher, models: &[ModelInfo]) {
    models.len().hash(h);
    for m in models {
        m.id.hash(h);
        m.name.hash(h);
        m.provider.hash(h);
        m.context_window.hash(h);
        m.supports_reasoning.hash(h);
    }
}

/// Fingerprint of every input to [`build_controls`].
fn controls_key(state: &AppState, hints: &ControlHints) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    hints.hash(&mut h);
    state.conversation.is_some().hash(&mut h);
    state.provider.hash(&mut h);
    state.model.hash(&mut h);
    state.thinking_level.as_str().hash(&mut h);
    for l in &state.available_thinking_levels {
        l.as_str().hash(&mut h);
    }
    hash_models(&mut h, &state.cached_models);
    let catalog: &BTreeMap<String, Vec<ModelInfo>> = &state.provider_models;
    for (p, models) in catalog {
        p.hash(&mut h);
        hash_models(&mut h, models);
    }
    for p in &state.cached_providers {
        p.name.hash(&mut h);
        p.driver.hash(&mut h);
        p.installed.hash(&mut h);
    }
    for c in &state.dynamic_commands {
        c.value.hash(&mut h);
        c.badge.hash(&mut h);
        c.description.hash(&mut h);
    }
    h.finish()
}

fn head(text: &str) -> (String, bool) {
    truncate_head(text, MAX_ITEM_TEXT_BYTES)
}

fn tail(text: &str) -> (String, bool) {
    truncate_tail(text, MAX_ITEM_TEXT_BYTES)
}

/// Convert one transcript entry into its wire form, bounding large fields.
#[must_use]
pub fn project_item(item: &TranscriptItem) -> ChatItemBody {
    match item {
        TranscriptItem::User { text } => {
            let (text, text_truncated) = head(text);
            ChatItemBody::User {
                text,
                text_truncated,
                images: Vec::new(),
            }
        }
        TranscriptItem::AgentMessage { from, text } => {
            let (text, text_truncated) = head(text);
            ChatItemBody::AgentMessage {
                from: from.clone(),
                text,
                text_truncated,
            }
        }
        TranscriptItem::Subagent(entry) => ChatItemBody::Subagent(subagent(entry)),
        TranscriptItem::Assistant {
            provider,
            model,
            thinking,
            text,
        } => {
            let (text, text_truncated) = head(text);
            let (thinking, thinking_truncated) = tail(thinking);
            ChatItemBody::Assistant {
                provider: provider.clone(),
                model: model.clone(),
                text,
                thinking,
                text_truncated,
                thinking_truncated,
            }
        }
        TranscriptItem::Tool {
            id,
            title,
            kind,
            status,
            input,
            output,
            images,
        } => {
            let edit = normalize_edit(title, kind.as_deref(), input.as_ref());
            let (input, input_truncated) = input
                .as_ref()
                .map(|v| bound_json(v, MAX_ITEM_TEXT_BYTES))
                .map_or((None, false), |(v, t)| (Some(v), t));
            let (output, output_truncated) = output
                .as_deref()
                .map(tail)
                .map_or((None, false), |(o, t)| (Some(o), t));
            ChatItemBody::Tool {
                tool_id: id.clone(),
                title: title.clone(),
                tool_kind: kind.clone(),
                status: *status,
                input,
                output,
                input_truncated,
                output_truncated,
                // Without a publisher (no thumbnail cache): references only.
                images: images
                    .iter()
                    .map(|img| ChatImageRef {
                        mime_type: img.mime_type.clone(),
                        path: img.path.clone(),
                        name: None,
                        width: None,
                        height: None,
                        bytes: None,
                        thumbnail: None,
                        thumbnail_omitted: None,
                    })
                    .collect(),
                edit,
            }
        }
        TranscriptItem::Bash {
            command,
            output,
            exit_code,
            excluded_from_context,
        } => {
            let (output, output_truncated) = tail(output);
            ChatItemBody::Bash {
                command: command.clone(),
                output,
                exit_code: *exit_code,
                excluded_from_context: *excluded_from_context,
                output_truncated,
            }
        }
        TranscriptItem::HotkeysTable => ChatItemBody::Hotkeys,
        TranscriptItem::System { text, level } => ChatItemBody::Notice {
            level: match level {
                NoticeLevel::Info => ChatNoticeLevel::Info,
                NoticeLevel::Warning => ChatNoticeLevel::Warning,
                NoticeLevel::Error => ChatNoticeLevel::Error,
                NoticeLevel::Muted => ChatNoticeLevel::Muted,
            },
            text: head(text).0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hux_core::{ApprovalMode, ToolCallStatus};
    use serde_json::json;

    fn state() -> AppState {
        AppState::with_cwd(
            std::env::temp_dir(),
            "fake".into(),
            Some("m1".into()),
            ApprovalMode::Ask,
            "sess-1".into(),
        )
    }

    fn params(epoch: Option<&str>, since: Option<u64>) -> ChatSnapshotParams {
        ChatSnapshotParams {
            protocol: 1,
            epoch: epoch.map(str::to_owned),
            since_revision: since,
            ..ChatSnapshotParams::default()
        }
    }

    #[test]
    fn monitors_and_wakes_are_live_metadata_not_foreground_turns() {
        let mut st = state();
        let mut chat = ChatPublisher::new();
        chat.sync(&st);
        let start = chat.revision();
        st.status_badges.insert("unrelated".into(), "private status".into());
        assert!(!chat.sync(&st));
        st.status_badges.insert("pi-monitor".into(), "◉ 1 monitor: qualify".into());
        assert!(chat.sync(&st));
        let delta = chat.snapshot(&st, "p", &params(Some(chat.epoch()), Some(start))).unwrap();
        assert!(!delta.full && delta.items.is_empty());
        assert_eq!(delta.status.monitors, ["◉ 1 monitor: qualify"]);
        assert_eq!(delta.status.phase, ChatPhase::Idle);
        st.status_badges.insert("pi-monitor".into(), "x\n界".repeat(600));
        assert!(chat.sync(&st));
        let snapshot = chat.snapshot(&st, "p", &params(None, None)).unwrap();
        assert!(snapshot.status.monitors[0].len() <= 515);
        assert!(!snapshot.status.monitors[0].contains('\n'));
        st.status_badges.clear();
        st.background_turn = true;
        assert!(chat.sync(&st));
        let wake = chat.snapshot(&st, "p", &params(None, None)).unwrap();
        assert!(wake.status.monitors.is_empty() && wake.status.background_turn);
        assert!(!wake.capabilities.cancel && !wake.status.streaming);
        assert_eq!(wake.turn, 0);
        st.background_turn = false;
        assert!(chat.sync(&st));
        assert!(!chat.snapshot(&st, "p", &params(None, None)).unwrap().status.background_turn);
    }

    #[test]
    fn revisions_deltas_and_unchanged() {
        let mut st = state();
        let mut chat = ChatPublisher::new();
        assert!(chat.sync(&st));
        let full = chat.snapshot(&st, "p", &params(None, None)).unwrap();
        assert!(full.full && !full.unchanged);
        assert_eq!(full.items, Vec::new());

        st.items.push(TranscriptItem::User { text: "hi".into() });
        st.streaming = true;
        st.append_text_delta("Hel");
        assert!(chat.sync(&st));
        assert_eq!(chat.turn(), 1);
        let r1 = chat.revision();
        assert!(!chat.sync(&st), "no change, no new revision");

        let unchanged = chat
            .snapshot(&st, "p", &params(Some(chat.epoch()), Some(r1)))
            .unwrap();
        assert!(unchanged.unchanged && unchanged.items.is_empty());

        st.append_text_delta("lo");
        assert!(chat.sync(&st));
        let delta = chat
            .snapshot(&st, "p", &params(Some(chat.epoch()), Some(r1)))
            .unwrap();
        assert!(!delta.full);
        assert_eq!(delta.items.len(), 1);
        assert_eq!(delta.items[0].index, 1);
        assert!(
            matches!(&delta.items[0].body, ChatItemBody::Assistant { text, .. } if text == "Hello")
        );
        assert_eq!(delta.history.total, 2);

        // A different epoch gets a full snapshot.
        let other = chat
            .snapshot(&st, "p", &params(Some("old"), Some(r1)))
            .unwrap();
        assert!(other.full);
        assert_eq!(other.items.len(), 2);
    }

    #[test]
    fn clear_starts_new_epoch_and_session_mismatch_is_stale() {
        let mut st = state();
        let mut chat = ChatPublisher::new();
        chat.sync(&st);
        let e1 = chat.epoch().to_owned();
        let r1 = chat.revision();
        st.items.push(TranscriptItem::User { text: "a".into() });
        st.items.clear();
        chat.sync(&st);
        assert_ne!(chat.epoch(), e1);
        assert!(chat.revision() > r1);
        let mut p = params(None, None);
        p.session_id = Some("other".into());
        assert_eq!(
            chat.snapshot(&st, "p", &p).unwrap_err().reason,
            ChatErrorReason::StaleSession
        );
    }

    #[test]
    fn history_window_is_bounded_and_pageable() {
        let mut st = state();
        for i in 0..30 {
            st.items.push(TranscriptItem::User {
                text: format!("m{i}"),
            });
        }
        let mut chat = ChatPublisher::new();
        chat.sync(&st);
        let mut p = params(None, None);
        p.limit = Some(10);
        let snap = chat.snapshot(&st, "p", &p).unwrap();
        assert_eq!((snap.history.start, snap.history.end), (20, 30));
        p.before_index = Some(20);
        let older = chat.snapshot(&st, "p", &p).unwrap();
        assert_eq!((older.history.start, older.history.end), (10, 20));
        assert_eq!(older.items[0].index, 10);
    }

    #[test]
    fn projects_tools_edits_and_truncates() {
        let item = TranscriptItem::Tool {
            id: "t1".into(),
            title: "edit".into(),
            kind: Some("edit".into()),
            status: ToolCallStatus::Completed,
            input: Some(json!({"path":"a.rs","edits":[{"oldText":"a","newText":"b"}]})),
            output: Some("x".repeat(MAX_ITEM_TEXT_BYTES + 10)),
            images: Vec::new(),
        };
        let ChatItemBody::Tool {
            edit,
            output_truncated,
            output,
            ..
        } = project_item(&item)
        else {
            panic!("tool");
        };
        assert!(output_truncated);
        assert_eq!(output.unwrap().len(), MAX_ITEM_TEXT_BYTES);
        assert_eq!(edit.unwrap().path.as_deref(), Some("a.rs"));
    }
}
