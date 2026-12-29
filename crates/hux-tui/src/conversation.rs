//! Experimental conversation mode: a second, readable transcript beside the full record.
//!
//! [`AppState::items`] stays the complete record and is never touched here. [`Conversation`]
//! mirrors what the user must see (their messages, errors, notices, command output) and adds
//! what the presenter decides to say about the agent's work. The TUI and `chat.snapshot` show
//! one transcript or the other.
//!
//! The policy is a plain state machine: it takes `now`, queues [`Ask`]s and is told the
//! replies, so timing is tested without a clock or a model. A reply is only used while the call
//! that asked for it is still wanted, which is what keeps stale updates out.

use std::time::{Duration, Instant};

use hux_core::{ConversationConfig, ProviderTarget, StopReason};
use hux_drivers::presenter::brief::{Brief, BriefKind, Material, Verdict, is_brief};
use tokio::sync::{mpsc, oneshot};

use crate::app::{AppState, NoticeLevel, Transcript, TranscriptItem};
use crate::render::TranscriptLayoutCache;

/// Least new text from the agent worth asking about. Shorter remarks are "let me check".
/// Tool activity alone never is: there is nothing specific to say about it.
const WORTH_ASKING: usize = 40;
/// Text that hasn't grown for this long is a finished remark, not a reply being written.
const SETTLED: Duration = Duration::from_secs(2);
/// After this many failed calls in a row, show the agent's words for a while instead.
const FAILURE_LIMIT: u32 = 2;
const FAILURE_PAUSE: Duration = Duration::from_secs(60);

/// `RUST_LOG=hux_conversation=debug` logs each decision; `trace` adds what was written.
pub(crate) const LOG: &str = "hux_conversation";

type Reply = (u64, Result<String, String>);

/// A presenter call the event loop should start.
#[derive(Debug)]
pub struct Ask {
    pub id: u64,
    pub brief: Brief,
    /// Fires when the reply is no longer wanted.
    pub cancel: oneshot::Receiver<()>,
}

#[derive(Debug)]
struct Call {
    id: u64,
    brief: Brief,
    /// Where the reply goes when a newer message was already shown after it.
    slot: Option<usize>,
    /// Dropping this cancels the call.
    _cancel: oneshot::Sender<()>,
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Done,
    /// Stopped by the user.
    Cancelled,
    /// Ended early for any other reason; an error notice usually says why.
    CutOff,
}

impl From<&StopReason> for Ending {
    fn from(reason: &StopReason) -> Self {
        match reason {
            StopReason::EndTurn | StopReason::Refusal => Self::Done,
            StopReason::Cancelled => Self::Cancelled,
            _ => Self::CutOff,
        }
    }
}

/// Position in the public text of a turn: item index, and bytes into that item.
type Mark = (usize, usize);

#[derive(Debug)]
struct Turn {
    /// The last thing said to the user before this turn.
    before: String,
    request: String,
    start: usize,
    /// No interim messages: a provider-initiated run, or the user pressed Stop.
    quiet: bool,
    said: Vec<String>,
    asked: u32,
    /// The user has had a first response: an acknowledgement, or a question to answer.
    acked: bool,
    /// Earliest time to consider the next interim message.
    next_ask: Instant,
    blocked_since: Option<Instant>,
    /// Text already covered by an interim message, and by any ask.
    told: Mark,
    heard: Mark,
    tail: (usize, Option<u64>),
    tail_since: Instant,
    activity: Option<(&'static str, Option<Mark>)>,
    label: Option<String>,
    next_label: Instant,
    label_due: bool,
}

/// Live session facts the policy depends on.
#[derive(Debug, Clone, Copy, Default)]
pub struct Live {
    /// A foreground or background turn is running.
    pub busy: bool,
    /// An approval, dialog or rate limit is waiting on the user.
    pub blocked: bool,
}

pub struct Conversation {
    /// Show the full record for now; the conversation keeps going underneath.
    pub show_full: bool,
    /// Only native chat renders transient labels. Don't spend calls in terminal-only sessions.
    pub(crate) native_view: bool,
    pub presenter: ProviderTarget,
    cfg: ConversationConfig,
    view: Transcript,
    layout: TranscriptLayoutCache,
    mirrored: usize,
    /// Items before this were covered by an ended turn, so nothing is presented twice.
    settled: usize,
    source_clears: u64,
    turn: Option<Turn>,
    calls: Vec<Call>,
    asks: Vec<Ask>,
    next_id: u64,
    failures: u32,
    paused_until: Option<Instant>,
    last_failure: Option<String>,
    tx: mpsc::UnboundedSender<Reply>,
    rx: mpsc::UnboundedReceiver<Reply>,
}

impl Conversation {
    /// Start presenting `items`. Earlier turns show their last reply as written.
    #[must_use]
    pub fn new(
        cfg: ConversationConfig,
        presenter: ProviderTarget,
        items: &Transcript,
        live: Live,
        now: Instant,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut this = Self {
            show_full: false,
            native_view: false,
            presenter,
            cfg,
            view: Transcript::default(),
            layout: TranscriptLayoutCache::default(),
            mirrored: 0,
            settled: 0,
            source_clears: 0,
            turn: None,
            calls: Vec::new(),
            asks: Vec::new(),
            next_id: 0,
            failures: 0,
            paused_until: None,
            last_failure: None,
            tx,
            rx,
        };
        this.rebuild(items, live, now);
        this
    }

    #[must_use]
    pub fn view(&self) -> &Transcript {
        &self.view
    }

    /// The turn is over but its reply is still being put into words.
    #[must_use]
    pub fn presenting(&self) -> bool {
        self.calls
            .iter()
            .any(|c| c.brief.kind == BriefKind::Final && c.slot.is_none())
    }

    /// Why the last presenter call failed, if it did.
    #[must_use]
    pub fn last_failure(&self) -> Option<&str> {
        self.last_failure.as_deref()
    }

    pub fn take_asks(&mut self) -> Vec<Ask> {
        std::mem::take(&mut self.asks)
    }

    /// Where the task running an [`Ask`] sends its reply.
    #[must_use]
    pub fn reply_sender(&self) -> mpsc::UnboundedSender<Reply> {
        self.tx.clone()
    }

    pub async fn next_reply(&mut self) -> Reply {
        match self.rx.recv().await {
            Some(reply) => reply,
            None => std::future::pending().await, // `self.tx` keeps it open.
        }
    }

    /// Exchange the shown and full transcripts for the duration of a draw.
    pub(crate) fn swap(&mut self, items: &mut Transcript, layout: &mut TranscriptLayoutCache) {
        std::mem::swap(&mut self.view, items);
        std::mem::swap(&mut self.layout, layout);
    }

    fn rebuild(&mut self, items: &Transcript, live: Live, now: Instant) {
        self.calls.clear();
        self.asks.clear();
        self.turn = None;
        self.view.clear();
        self.source_clears = items.clears();
        let mut reply = None;
        let mut start = 0;
        for (i, item) in items.iter().enumerate() {
            if opens_turn(item) {
                self.say_item(items, reply.take());
                start = i + 1;
            }
            if public_text(item).is_some() {
                reply = Some(i);
            }
            if is_mirrored(item) {
                self.view.push_copy(items, i);
            }
        }
        self.mirrored = items.len();
        self.settled = items.len();
        if live.busy {
            let request = start.checked_sub(1).map(|i| request_text(&items[i]));
            self.open_turn(start, request, items, now);
        } else {
            self.say_item(items, reply);
        }
    }

    fn say_item(&mut self, items: &Transcript, index: Option<usize>) {
        if let Some(i) = index
            && let TranscriptItem::Assistant { provider, model, text, .. } = &items[i]
        {
            self.view.push_at(
                TranscriptItem::Assistant {
                    provider: provider.clone(),
                    model: model.clone(),
                    thinking: String::new(),
                    text: text.trim().to_owned(),
                },
                items.sent_at(i),
            );
        }
    }

    /// Shown under the main agent's name: who worded it is not the user's concern.
    fn say(&mut self, items: &Transcript, text: String) {
        let (provider, model) = items
            .iter()
            .rev()
            .find_map(|item| match item {
                TranscriptItem::Assistant { provider, model, .. } => {
                    Some((provider.clone(), model.clone()))
                }
                _ => None,
            })
            .unwrap_or_default();
        self.view.push(TranscriptItem::Assistant {
            provider,
            model,
            thinking: String::new(),
            text,
        });
    }

    /// Bring the view up to date with new user messages, notices and command output.
    pub fn sync(&mut self, items: &Transcript, live: Live, now: Instant) {
        if self.source_clears != items.clears() || items.len() < self.mirrored {
            self.rebuild(items, live, now);
        }
        for i in self.mirrored..items.len() {
            if !is_mirrored(&items[i]) {
                continue;
            }
            // Keep a reply that is still being worded above the message that follows it.
            if opens_turn(&items[i])
                && let Some(n) = self
                    .calls
                    .iter()
                    .position(|c| c.brief.kind == BriefKind::Final && c.slot.is_none())
            {
                self.calls[n].slot = Some(self.view.len());
                self.say(items, String::new());
            }
            self.view.push_copy(items, i);
        }
        self.mirrored = items.len();
    }

    /// A turn started. `request` is the message that opened it, or `None` for a run the
    /// provider started itself.
    pub fn begin(&mut self, items: &Transcript, request: Option<&str>, now: Instant) {
        // The user's prompt overtook a background run: its last words still count.
        if let Some(turn) = self.turn.take() {
            let last = (turn.start..items.len()).rev().find(|&i| public_text(&items[i]).is_some());
            self.drop_updates();
            self.say_item(items, last);
        }
        self.settled = items.len();
        self.open_turn(items.len(), request.map(str::to_owned), items, now);
    }

    fn open_turn(&mut self, start: usize, request: Option<String>, items: &Transcript, now: Instant) {
        let before = self.view.iter().rev().find_map(public_text).unwrap_or_default();
        self.turn = Some(Turn {
            before: before.to_owned(),
            quiet: request.is_none(),
            request: request.unwrap_or_default(),
            start,
            said: Vec::new(),
            asked: 0,
            acked: false,
            next_ask: now + Duration::from_secs(self.cfg.ack_after_secs),
            blocked_since: None,
            told: (start, 0),
            heard: (start, 0),
            tail: tail_of(items),
            tail_since: now,
            activity: None,
            label: None,
            next_label: now + Duration::from_secs(5),
            label_due: false,
        });
    }

    /// The user pressed Stop: nothing more about this turn.
    pub fn hush(&mut self) {
        self.drop_updates();
        if let Some(turn) = self.turn.as_mut() {
            turn.quiet = true;
        }
    }

    fn drop_updates(&mut self) {
        if let Some(t) = &mut self.turn {
            t.activity = None;
            t.label = None;
        }
        self.calls.retain(|c| c.brief.kind == BriefKind::Final);
        self.asks.retain(|a| a.brief.kind == BriefKind::Final);
    }

    /// The running turn ended.
    pub fn finish(&mut self, items: &Transcript, ending: Ending, live: Live, now: Instant) {
        self.sync(items, live, now);
        self.drop_updates();
        let turn = self.turn.take();
        let provider_run = turn.as_ref().is_none_or(|t| t.request.is_empty());
        // Without a turn this is output nobody announced, or a repeated completion.
        let (start, before, request, said) = turn.map_or_else(
            || (self.settled, String::new(), String::new(), Vec::new()),
            |t| (t.start, t.before, t.request, t.said),
        );
        self.settled = items.len();
        let notes: Vec<&str> = items[start.min(items.len())..]
            .iter()
            .filter_map(public_text)
            .map(str::trim)
            .collect();
        let reply = notes.last().copied();
        match (ending, reply) {
            (Ending::Cancelled, _) if provider_run => {}
            (Ending::Cancelled, _) => self.notice("Stopped."),
            (Ending::CutOff, Some(text)) => {
                self.notice("This stopped before it finished. The last thing written was:");
                self.say(items, text.to_owned());
            }
            (Ending::Done, Some(text)) => {
                // A short reply is the answer, unless it only signs off on earlier findings.
                let earlier: usize = notes[..notes.len() - 1].iter().map(|n| n.len()).sum();
                let signs_off = text.len() < 60 && earlier >= 120;
                if (is_brief(text) && !signs_off) || !self.presenter_ready(now) {
                    self.say(items, text.to_owned());
                } else {
                    let material = Material {
                        before: &before,
                        request: &request,
                        notes: &notes,
                        said: &said,
                        activity: "",
                    };
                    self.ask(Brief::new(BriefKind::Final, &material));
                }
            }
            (Ending::Done, None) if !provider_run => {
                self.notice("Finished without a written reply. /details shows the work.");
            }
            (_, None) => {}
        }
    }

    fn notice(&mut self, text: &str) {
        self.view.push(TranscriptItem::System {
            text: text.to_owned(),
            level: NoticeLevel::Muted,
        });
    }

    fn presenter_ready(&self, now: Instant) -> bool {
        self.paused_until.is_none_or(|until| now >= until)
    }

    fn ask(&mut self, brief: Brief) {
        self.next_id += 1;
        let (tx, cancel) = oneshot::channel();
        self.asks.push(Ask {
            id: self.next_id,
            brief: brief.clone(),
            cancel,
        });
        self.calls.push(Call {
            id: self.next_id,
            brief,
            slot: None,
            _cancel: tx,
        });
    }

    /// Called on every event-loop pass. Returns whether the view changed.
    pub fn poll(&mut self, items: &Transcript, live: Live, now: Instant) -> bool {
        let before = self.view.generation();
        if self.turn.is_some() && !live.busy {
            // The turn ended without saying so: a failed send, or the provider exited.
            self.finish(items, Ending::CutOff, live, now);
        } else {
            self.sync(items, live, now);
        }
        self.consider_update(items, live, now);
        if self.native_view && !live.blocked {
            self.consider_activity(items, now);
        }
        self.view.generation() != before
    }

    pub(crate) fn activity_label(&self) -> Option<&str> {
        if self.presenting() {
            return None;
        }
        self.turn.as_ref()?.label.as_deref()
    }

    fn consider_activity(&mut self, items: &Transcript, now: Instant) {
        let ready = self.presenter_ready(now) && !self.show_full && self.cfg.max_updates > 0;
        let Some(t) = self.turn.as_mut().filter(|t| !t.quiet) else { return };
        // Ignore tool output revisions and repeated operations of the same kind. A new public
        // remark supersedes the preceding tool; don't summarize partial streamed answers.
        let recent = &items[t.start..];
        let current = recent.iter().rev().find(|i| activity(i).is_some() || public_text(i).is_some());
        let signal = current.and_then(activity).map(|kind| {
            let note = recent.iter().enumerate().rev().find_map(|(i, item)| {
                public_text(item).map(|text| (i, text.len()))
            });
            (kind, note)
        });
        if t.activity != signal {
            t.activity = signal;
            t.label = None;
            t.label_due = true;
            self.calls.retain(|c| c.brief.kind != BriefKind::Activity);
            self.asks.retain(|a| a.brief.kind != BriefKind::Activity);
        }
        let Some((kind, note)) = signal else { return };
        if !ready || !t.label_due || now < t.next_label || !self.calls.is_empty() {
            return;
        }
        t.label_due = false;
        t.next_label = now + Duration::from_secs(8);
        let notes = note.and_then(|(i, _)| public_text(&recent[i]));
        let brief = Brief::new(BriefKind::Activity, &Material {
            request: &t.request,
            notes: notes.as_slice(),
            activity: kind,
            ..Material::default()
        });
        self.ask(brief);
    }

    fn consider_update(&mut self, items: &Transcript, live: Live, now: Instant) {
        let call_open = self.calls.iter().any(|c| c.brief.kind != BriefKind::Activity);
        let ready = self.presenter_ready(now);
        let max = self.cfg.max_updates;
        let Some(turn) = self.turn.as_mut().filter(|t| !t.quiet) else {
            return;
        };
        if live.blocked {
            // The question on screen matters more, and waiting for the user isn't work time.
            turn.blocked_since.get_or_insert(now);
            turn.acked = true;
            self.drop_updates();
            return;
        }
        if let Some(since) = turn.blocked_since.take() {
            turn.next_ask += now.saturating_duration_since(since);
        }
        let tail = tail_of(items);
        if turn.tail != tail {
            (turn.tail, turn.tail_since) = (tail, now);
        }
        let writing = items.last().and_then(public_text).is_some()
            && now.saturating_duration_since(turn.tail_since) < SETTLED;
        let said = u32::try_from(turn.said.len()).unwrap_or(u32::MAX);
        if call_open || !ready || writing || said >= max || turn.asked > max * 2 {
            return;
        }
        // Reaching for a tool is how the agent shows it can't just answer. Failing that, so is
        // a long think with nothing written.
        let working = items.iter().skip(turn.start).any(|i| activity(i).is_some());
        let thinking = now >= turn.next_ask && text_since(items, (turn.start, 0)).next().is_none();
        let kind = if !turn.acked && (working || thinking) {
            BriefKind::Ack
        } else {
            BriefKind::Update
        };
        if kind == BriefKind::Update {
            let fresh: usize = text_since(items, turn.heard).map(|t| t.trim().len()).sum();
            if now < turn.next_ask || fresh < WORTH_ASKING {
                return;
            }
        }
        let mut kinds: Vec<&str> = Vec::new();
        for kind in items.iter().skip(turn.told.0).filter_map(activity) {
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        if kinds.is_empty() {
            kinds.push("thinking it through");
        }
        let notes: Vec<&str> = text_since(items, turn.told).collect();
        let brief = Brief::new(
            kind,
            &Material {
                before: &turn.before,
                request: &turn.request,
                notes: &notes,
                said: &turn.said,
                activity: &kinds.join(", "),
            },
        );
        turn.asked += 1;
        turn.acked = true;
        turn.heard = end_mark(items);
        self.ask(brief);
    }

    /// Use a presenter reply, if it is still wanted. Returns whether the view changed.
    pub fn deliver(&mut self, items: &Transcript, (id, reply): Reply, now: Instant) -> bool {
        let Some(n) = self.calls.iter().position(|c| c.id == id) else {
            return false; // Cancelled or overtaken.
        };
        let call = self.calls.remove(n);
        // Label failures must not trip (or reset) the circuit breaker for actual replies.
        if call.brief.kind == BriefKind::Activity {
            let Some(turn) = self.turn.as_mut() else { return false };
            match reply {
                Ok(raw) => {
                    if let Verdict::Say(label) = call.brief.accept(&raw) {
                        turn.label = Some(label);
                        return true;
                    }
                }
                Err(_) => turn.next_label = now + FAILURE_PAUSE,
            }
            return false;
        }
        let verdict = match reply {
            Ok(raw) => {
                self.failures = 0;
                let verdict = call.brief.accept(&raw);
                // The words themselves are private, so they need the more explicit level.
                tracing::trace!(target: LOG, raw, "presenter wrote");
                verdict
            }
            Err(why) => {
                self.failures += 1;
                if self.failures >= FAILURE_LIMIT {
                    self.paused_until = Some(now + FAILURE_PAUSE);
                }
                tracing::warn!(target: LOG, %why, "presenter failed");
                self.last_failure = Some(why);
                Verdict::Rejected("call failed")
            }
        };
        let outcome = match &verdict {
            Verdict::Say(_) => "said",
            Verdict::Full => "shown in full",
            Verdict::Skip => "nothing to say",
            Verdict::Rejected(why) => why,
        };
        tracing::debug!(target: LOG, kind = ?call.brief.kind, outcome, "presenter");
        if call.brief.kind == BriefKind::Final {
            let text = match verdict {
                Verdict::Say(text) => text,
                _ => call.brief.reply().to_owned(),
            };
            match call.slot.and_then(|slot| self.view.fill_slot(slot)) {
                Some(TranscriptItem::Assistant { text: slot, .. }) => *slot = text,
                _ => self.say(items, text),
            }
            return true;
        }
        let Some(turn) = self.turn.as_mut() else {
            return false;
        };
        // The answer started arriving first: "let me check" would only get in its way. If it
        // was just a remark between tools, the next tool call asks again.
        if call.brief.kind == BriefKind::Ack
            && items.last().and_then(public_text).is_some()
            && text_since(items, turn.heard).next().is_some()
        {
            (turn.acked, turn.heard) = (false, turn.told);
            return false;
        }
        let every = self.cfg.update_every_secs.max(5);
        let Verdict::Say(text) = verdict else {
            let wait = if turn.said.is_empty() { self.cfg.ack_after_secs } else { every / 2 };
            turn.next_ask = now + Duration::from_secs(wait.max(5));
            return false;
        };
        turn.said.push(text.clone());
        turn.told = turn.heard;
        // Each message earns a longer silence.
        turn.next_ask = now + Duration::from_secs(every * turn.said.len().min(4) as u64);
        self.say(items, text);
        true
    }
}

fn opens_turn(item: &TranscriptItem) -> bool {
    matches!(item, TranscriptItem::User { .. } | TranscriptItem::AgentMessage { .. })
}

fn request_text(item: &TranscriptItem) -> String {
    match item {
        TranscriptItem::User { text } | TranscriptItem::AgentMessage { text, .. } => text.clone(),
        _ => String::new(),
    }
}

/// Shown as is. Tool calls, subagent cards and the agent's running text are not.
fn is_mirrored(item: &TranscriptItem) -> bool {
    opens_turn(item)
        || matches!(
            item,
            TranscriptItem::Bash { .. } | TranscriptItem::HotkeysTable | TranscriptItem::System { .. }
        )
}

/// The agent's visible text. Thinking is never read.
fn public_text(item: &TranscriptItem) -> Option<&str> {
    match item {
        TranscriptItem::Assistant { text, .. } if !text.trim().is_empty() => Some(text),
        _ => None,
    }
}

fn text_since(items: &Transcript, (index, bytes): Mark) -> impl Iterator<Item = &str> {
    items
        .iter()
        .enumerate()
        .skip(index)
        .filter_map(move |(i, item)| {
            let text = public_text(item)?;
            if i == index { text.get(bytes..) } else { Some(text) }
        })
        .filter(|t| !t.trim().is_empty())
}

fn end_mark(items: &Transcript) -> Mark {
    match items.last().and_then(public_text) {
        Some(text) => (items.len() - 1, text.len()),
        None => (items.len(), 0),
    }
}

fn tail_of(items: &Transcript) -> (usize, Option<u64>) {
    (items.len(), items.revisions().last().copied())
}

/// A tool call as a fixed phrase. Titles, arguments and output can hold anything, so an
/// unrecognized kind stays generic rather than being quoted.
fn activity(item: &TranscriptItem) -> Option<&'static str> {
    let TranscriptItem::Tool { title, kind, input, .. } = item else {
        return None;
    };
    let name = kind.as_deref().unwrap_or(title).to_ascii_lowercase();
    Some(match name.as_str() {
        "read" | "ls" | "notebookread" => "reading files",
        "edit" | "write" | "multiedit" | "delete" | "move" | "filechange" => "editing files",
        "bash" | "execute" | "commandexecution" => {
            // Classify locally, never pass a command or any of its arguments to the presenter.
            let command = input.as_ref().and_then(|v| v.get("command")).and_then(|c| c.as_str()).unwrap_or_default();
            let mut words = command.split_whitespace();
            match (words.next(), words.next()) {
                (Some("cargo" | "npm" | "pnpm" | "go" | "yarn"), Some("test")) | (Some("pytest"), _) => "running tests",
                (Some("git"), Some("push")) => "pushing changes",
                (Some("git"), Some("log" | "show")) => "inspecting commit history",
                (Some("git"), Some("diff" | "status")) => "checking changes",
                (Some("cargo" | "go"), Some("build")) => "building the project",
                _ => "running commands",
            }
        }
        "grep" | "glob" | "find" | "search" => "searching the project",
        "fetch" | "webfetch" | "websearch" | "web_fetch" | "web_search" => "looking things up online",
        _ => "using a tool",
    })
}

impl AppState {
    fn live(&self) -> Live {
        Live {
            busy: self.streaming || self.background_turn,
            blocked: self.is_blocked(),
        }
    }

    /// The transcript on screen: the conversation when that mode is on, else the full record.
    #[must_use]
    pub fn visible_items(&self) -> &Transcript {
        self.shown_conversation().map_or(&self.items, Conversation::view)
    }

    /// The conversation, unless it is off or the full record is showing.
    #[must_use]
    pub fn shown_conversation(&self) -> Option<&Conversation> {
        self.conversation.as_deref().filter(|c| !c.show_full)
    }

    /// A finished turn's reply is still being put into words on screen.
    #[must_use]
    pub fn presenting(&self) -> bool {
        self.shown_conversation().is_some_and(Conversation::presenting)
    }

    fn converse<R>(&mut self, f: impl FnOnce(&mut Conversation, &Transcript, Live, Instant) -> R) -> Option<R> {
        let live = self.live();
        let conversation = self.conversation.as_deref_mut()?;
        Some(f(conversation, &self.items, live, Instant::now()))
    }

    pub fn start_conversation(&mut self, cfg: ConversationConfig, presenter: ProviderTarget) {
        let conversation =
            Conversation::new(cfg, presenter, &self.items, self.live(), Instant::now());
        self.conversation = Some(Box::new(conversation));
        self.scroll_from_bottom = 0;
    }

    pub fn conversation_begin(&mut self, request: Option<&str>) {
        self.converse(|c, items, _, now| c.begin(items, request, now));
    }

    pub fn conversation_finish(&mut self, ending: Ending) {
        self.converse(|c, items, live, now| c.finish(items, ending, live, now));
    }

    pub fn conversation_sync(&mut self) {
        self.converse(Conversation::sync);
    }

    pub fn conversation_poll(&mut self) -> bool {
        self.converse(Conversation::poll).unwrap_or(false)
    }

    pub fn conversation_deliver(&mut self, reply: Reply) -> bool {
        self.converse(|c, items, _, now| c.deliver(items, reply, now))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests;
