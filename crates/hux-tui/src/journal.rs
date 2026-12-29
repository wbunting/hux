//! Write-through journal of the turn that is streaming now.
//!
//! hux used to save a reply only once the turn finished, so a pane killed
//! mid-turn (for example by the agent restarting `keeld`) came back with the
//! user's message and nothing else. The journal writes each part of a turn
//! (user message, text segments, tool calls) to the session store as it
//! arrives: text at most every [`TEXT_CHECKPOINT`] and at every boundary,
//! tool calls on every status change. A turn left `running` by a dead
//! process is settled as interrupted on the next resume.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use hux_core::events::ToolCallStatus;
use hux_core::store::{SessionMessage, TurnPart, TurnStatus};
use hux_core::{INTERRUPTED_TURN_NOTE, SessionStore, StopReason};
use serde_json::Value;

use crate::app::{NoticeLevel, TranscriptItem};

/// Longest a streamed text segment stays unsaved while deltas keep coming.
pub const TEXT_CHECKPOINT: Duration = Duration::from_millis(300);
const TOOL_OUTPUT_LIMIT: usize = 4_000;
const TOOL_INPUT_LIMIT: usize = 2_000;
const SUMMARY_OUTPUT_LIMIT: usize = 1_500;
const SUMMARY_INPUT_LIMIT: usize = 400;

/// Shown on resume after the last part of an interrupted turn.
pub const INTERRUPTED_NOTICE: &str = "Previous turn was interrupted before it finished (the agent process stopped). \
     The output above may be incomplete, and tool calls may have run.";

#[derive(Debug, Clone, PartialEq)]
struct ToolSnapshot {
    title: String,
    kind: Option<String>,
    status: ToolCallStatus,
    input: Option<Value>,
    output: Option<String>,
}

#[derive(Debug)]
struct OpenTurn {
    id: String,
    session_id: String,
    provider: String,
    model: Option<String>,
    next_part: i64,
    text: Option<(i64, String)>,
    text_dirty: bool,
    tools: HashMap<String, (i64, ToolSnapshot)>,
    dirty_tools: Vec<String>,
    last_flush: Instant,
}

impl OpenTurn {
    fn alloc_part(&mut self) -> i64 {
        let n = self.next_part;
        self.next_part += 1;
        n
    }
}

#[derive(Debug, Default)]
pub struct TurnJournal {
    open: Option<OpenTurn>,
    /// Last write error, kept until reported so a failing disk is not silent.
    pub error: Option<String>,
    /// Image previews being built for rows of this session's turns.
    pub previews: crate::chat_previews::Queue,
}

impl TurnJournal {
    #[must_use]
    pub fn turn_id(&self) -> Option<&str> {
        self.open.as_ref().map(|t| t.id.as_str())
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Start a new turn. A turn still open (a background run the user's
    /// prompt overtook) is settled as completed first; any of its late events
    /// land in the new turn, which keeps the transcript in arrival order.
    pub fn begin(
        &mut self,
        store: &SessionStore,
        session_id: &str,
        origin: &str,
        provider: &str,
        model: Option<&str>,
    ) {
        self.finish(store, TurnStatus::Completed, None);
        match store.begin_turn(session_id, origin, std::process::id()) {
            Ok(id) => {
                self.open = Some(OpenTurn {
                    id,
                    session_id: session_id.to_owned(),
                    provider: provider.to_owned(),
                    model: model.map(str::to_owned),
                    next_part: 0,
                    text: None,
                    text_dirty: false,
                    tools: HashMap::new(),
                    dirty_tools: Vec::new(),
                    last_flush: Instant::now(),
                });
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    /// Open a background turn if nothing is open, for events that arrive
    /// without a prompt (monitor wakes, provider-initiated runs).
    pub fn ensure_open(
        &mut self,
        store: &SessionStore,
        session_id: &str,
        provider: &str,
        model: Option<&str>,
    ) {
        if self.open.is_none() {
            self.begin(store, session_id, "background", provider, model);
        }
    }

    /// Write a whole message (the user's prompt, a pane message, a steer)
    /// into the open turn now, after any text streamed before it.
    pub fn record_message(&mut self, store: &SessionStore, role: &str, content: &str) -> bool {
        self.close_text_segment(store);
        let Some(turn) = self.open.as_mut() else {
            return false;
        };
        let part_no = turn.alloc_part();
        let part = TurnPart {
            part_no,
            role,
            kind: "text",
            content,
            meta: None,
        };
        let res = store.write_turn_parts(
            &turn.session_id,
            &turn.id,
            &[part],
            &turn.provider,
            turn.model.as_deref(),
            None,
        );
        if let Err(err) = res {
            self.error = Some(err.to_string());
        }
        true
    }

    pub fn text(&mut self, delta: &str) {
        let Some(turn) = self.open.as_mut() else {
            return;
        };
        if turn.text.is_none() {
            let part_no = turn.alloc_part();
            turn.text = Some((part_no, String::new()));
        }
        if let Some((_, text)) = turn.text.as_mut() {
            text.push_str(delta);
            turn.text_dirty = true;
        }
    }

    /// Merge a tool update (same rules as the live transcript) and save it
    /// at once, closing the text segment before it.
    #[allow(clippy::too_many_arguments)]
    pub fn tool(
        &mut self,
        store: &SessionStore,
        id: &str,
        title: &str,
        kind: Option<&str>,
        status: ToolCallStatus,
        input: Option<&Value>,
        output: Option<&str>,
    ) {
        if self.open.is_none() {
            return;
        }
        let is_new = self
            .open
            .as_ref()
            .is_some_and(|t| !t.tools.contains_key(id));
        if is_new {
            self.close_text_segment(store);
        }
        let Some(turn) = self.open.as_mut() else {
            return;
        };
        if is_new {
            let part_no = turn.alloc_part();
            turn.tools.insert(
                id.to_owned(),
                (
                    part_no,
                    ToolSnapshot {
                        title: title.to_owned(),
                        kind: None,
                        status,
                        input: None,
                        output: None,
                    },
                ),
            );
        }
        if let Some((_, snap)) = turn.tools.get_mut(id) {
            if title != "tool_result" {
                title.clone_into(&mut snap.title);
            }
            if let Some(k) = kind {
                snap.kind = Some(k.to_owned());
            }
            snap.status = status;
            if let Some(i) = input {
                snap.input = Some(i.clone());
            }
            if let Some(o) = output {
                snap.output = Some(o.to_owned());
            }
        }
        if !turn.dirty_tools.iter().any(|t| t == id) {
            turn.dirty_tools.push(id.to_owned());
        }
        self.flush(store);
    }

    /// Save dirty text once [`TEXT_CHECKPOINT`] has passed since the last save.
    pub fn maybe_flush(&mut self, store: &SessionStore) {
        if self
            .open
            .as_ref()
            .is_some_and(|t| t.text_dirty && t.last_flush.elapsed() >= TEXT_CHECKPOINT)
        {
            self.flush(store);
        }
    }

    /// Save everything not yet written. Dirty state survives a failed write
    /// so the next flush retries it.
    pub fn flush(&mut self, store: &SessionStore) -> bool {
        self.write(store, None)
    }

    /// Save the rest of the turn and settle it, in one transaction.
    pub fn finish(&mut self, store: &SessionStore, status: TurnStatus, stop_reason: Option<&str>) {
        if self.open.is_some() {
            self.write(store, Some((status, stop_reason)));
            self.open = None;
        }
    }

    pub fn finish_for_stop(&mut self, store: &SessionStore, stop_reason: &StopReason) {
        let (status, label) = match stop_reason {
            StopReason::EndTurn => (TurnStatus::Completed, "end_turn".to_owned()),
            StopReason::MaxTokens => (TurnStatus::Completed, "max_tokens".to_owned()),
            StopReason::Refusal => (TurnStatus::Completed, "refusal".to_owned()),
            StopReason::Other(s) => (TurnStatus::Completed, s.clone()),
            StopReason::Cancelled => (TurnStatus::Cancelled, "cancelled".to_owned()),
            StopReason::Error => (TurnStatus::Failed, "error".to_owned()),
            // The provider died mid-turn: its work is as incomplete as a crash.
            StopReason::TransportLost => (TurnStatus::Interrupted, "transport_lost".to_owned()),
        };
        self.finish(store, status, Some(&label));
    }

    fn close_text_segment(&mut self, store: &SessionStore) {
        if self.open.as_ref().is_some_and(|t| t.text.is_some()) {
            self.flush(store);
            if let Some(turn) = self.open.as_mut() {
                turn.text = None;
            }
        }
    }

    fn write(&mut self, store: &SessionStore, finish: Option<(TurnStatus, Option<&str>)>) -> bool {
        let Some(turn) = self.open.as_mut() else {
            return true;
        };
        if !turn.text_dirty && turn.dirty_tools.is_empty() && finish.is_none() {
            return true;
        }
        let mut owned: Vec<(i64, &'static str, &'static str, String, Option<String>)> = Vec::new();
        if turn.text_dirty
            && let Some((part_no, text)) = &turn.text
        {
            owned.push((*part_no, "assistant", "text", text.clone(), None));
        }
        for id in &turn.dirty_tools {
            if let Some((part_no, snap)) = turn.tools.get(id) {
                owned.push((
                    *part_no,
                    "tool",
                    "tool",
                    tool_summary(snap),
                    Some(tool_meta(id, snap)),
                ));
            }
        }
        let parts: Vec<TurnPart<'_>> = owned
            .iter()
            .map(|(part_no, role, kind, content, meta)| TurnPart {
                part_no: *part_no,
                role,
                kind,
                content,
                meta: meta.as_deref(),
            })
            .collect();
        let res = store.write_turn_parts(
            &turn.session_id,
            &turn.id,
            &parts,
            &turn.provider,
            turn.model.as_deref(),
            finish,
        );
        turn.last_flush = Instant::now();
        match res {
            Ok(()) => {
                turn.text_dirty = false;
                turn.dirty_tools.clear();
                true
            }
            Err(err) => {
                self.error = Some(err.to_string());
                false
            }
        }
    }
}

fn status_label(status: ToolCallStatus) -> &'static str {
    match status {
        ToolCallStatus::Pending => "pending",
        ToolCallStatus::InProgress => "running",
        ToolCallStatus::Completed => "completed",
        ToolCallStatus::Failed => "failed",
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let cut = s.floor_char_boundary(max);
    format!("{}… [{} bytes truncated]", &s[..cut], s.len() - cut)
}

/// Readable text for the row's `content`, used by handoff and CLI readers.
fn tool_summary(snap: &ToolSnapshot) -> String {
    let mut out = format!("{} ({})", snap.title, status_label(snap.status));
    if let Some(input) = &snap.input {
        out.push_str("\ninput: ");
        out.push_str(&truncate(&input.to_string(), SUMMARY_INPUT_LIMIT));
    }
    if let Some(output) = snap.output.as_deref().filter(|o| !o.trim().is_empty()) {
        out.push_str("\noutput:\n");
        out.push_str(&truncate(output.trim_end(), SUMMARY_OUTPUT_LIMIT));
    }
    out
}

fn tool_meta(id: &str, snap: &ToolSnapshot) -> String {
    let input = snap.input.as_ref().map(|i| {
        let raw = i.to_string();
        if raw.len() > TOOL_INPUT_LIMIT {
            Value::String(truncate(&raw, TOOL_INPUT_LIMIT))
        } else {
            i.clone()
        }
    });
    serde_json::json!({
        "id": id,
        "title": snap.title,
        "kind": snap.kind,
        "status": snap.status,
        "input": input,
        "output": snap.output.as_deref().map(|o| truncate(o, TOOL_OUTPUT_LIMIT)),
    })
    .to_string()
}

fn tool_item_from_meta(msg: &SessionMessage) -> Option<TranscriptItem> {
    let meta: Value = serde_json::from_str(msg.meta.as_deref()?).ok()?;
    let status = serde_json::from_value(meta.get("status")?.clone()).ok()?;
    Some(TranscriptItem::Tool {
        id: meta.get("id")?.as_str()?.to_owned(),
        title: meta.get("title")?.as_str()?.to_owned(),
        kind: meta.get("kind").and_then(Value::as_str).map(str::to_owned),
        status,
        input: meta.get("input").filter(|v| !v.is_null()).cloned(),
        output: meta
            .get("output")
            .and_then(Value::as_str)
            .map(str::to_owned),
        images: Vec::new(),
    })
}

/// Rebuild a stored row as a transcript item.
#[must_use]
pub fn transcript_item_from_stored(msg: SessionMessage) -> TranscriptItem {
    if msg.kind == "tool" {
        if let Some(item) = tool_item_from_meta(&msg) {
            return item;
        }
        return TranscriptItem::System {
            text: msg.content,
            level: NoticeLevel::Muted,
        };
    }
    if msg.role == "agent_message" {
        if let Some((from, text)) = crate::parse_pane_message(&msg.content) {
            return TranscriptItem::AgentMessage { from, text };
        }
        return TranscriptItem::AgentMessage {
            from: crate::AgentMessageSender::default(),
            text: msg.content,
        };
    }
    if msg.role == "user" {
        if let Some((from, text)) = crate::parse_pane_message(&msg.content) {
            return TranscriptItem::AgentMessage { from, text };
        }
        return TranscriptItem::User { text: msg.content };
    }
    TranscriptItem::Assistant {
        provider: msg.provider,
        model: msg.model,
        thinking: String::new(),
        text: msg.content,
    }
}

/// Settle turns whose process died, then rebuild the transcript with a
/// notice after each interrupted turn. Returns the items and how many
/// turns were settled as interrupted just now.
pub fn restore_transcript(
    store: &SessionStore,
    session_id: &str,
) -> hux_core::Result<(Vec<TranscriptItem>, usize)> {
    restore(store, session_id, false).map(|r| (r.items, r.settled))
}

/// A restored transcript with the validated image previews saved for its items.
#[derive(Debug, Default)]
pub struct Restored {
    pub items: Vec<TranscriptItem>,
    pub settled: usize,
    /// `(item index, refs)` for user and tool items that had previews.
    pub images: Vec<(usize, Vec<hux_core::chat::ChatImageRef>)>,
}

/// [`restore_transcript`] plus the image previews the native chat view shows.
pub fn restore_with_previews(store: &SessionStore, session_id: &str) -> hux_core::Result<Restored> {
    restore(store, session_id, true)
}

fn restore(store: &SessionStore, session_id: &str, previews: bool) -> hux_core::Result<Restored> {
    let settled = store.recover_interrupted_turns(session_id, process_alive)?;
    let statuses = store.turn_statuses(session_id)?;
    let messages = if previews {
        store.chat_messages(session_id)?
    } else {
        store.get_messages(session_id)?
    };
    let mut items = Vec::with_capacity(messages.len());
    let mut images = Vec::new();
    let mut iter = messages.into_iter().peekable();
    while let Some(msg) = iter.next() {
        let turn = msg.turn_id.clone();
        let refs = msg.unvalidated_chat_images();
        let item = transcript_item_from_stored(msg);
        if let Some(refs) = refs
            && matches!(item, TranscriptItem::User { .. } | TranscriptItem::Tool { .. })
        {
            let refs = crate::chat_previews::validate(refs);
            if !refs.is_empty() {
                images.push((items.len(), refs));
            }
        }
        items.push(item);
        let ends_turn = turn
            .as_ref()
            .is_some_and(|t| iter.peek().and_then(|next| next.turn_id.as_ref()) != Some(t));
        if ends_turn
            && turn
                .as_ref()
                .and_then(|t| statuses.get(t))
                .is_some_and(|s| *s == TurnStatus::Interrupted)
        {
            items.push(TranscriptItem::System {
                text: INTERRUPTED_NOTICE.to_owned(),
                level: NoticeLevel::Warning,
            });
        }
    }
    Ok(Restored {
        items,
        settled,
        images,
    })
}

/// Context for the next prompt after a turn was found interrupted, for
/// providers that resume their own native session.
#[must_use]
pub fn interrupted_prompt_note() -> String {
    format!("<hux_notice>\n{INTERRUPTED_TURN_NOTE}\n</hux_notice>")
}

fn process_alive(pid: u32) -> bool {
    // A turn owned by this pid cannot be live: this process just started or
    // settled its own turn before switching sessions.
    if pid == std::process::id() {
        return false;
    }
    let proc_root = Path::new("/proc");
    if proc_root.join("self").exists() {
        return proc_root.join(pid.to_string()).exists();
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
