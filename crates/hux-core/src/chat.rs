//! Native live conversation API served on the per-pane inbox socket.
//!
//! `chat.snapshot` returns a structured, revisioned view of the running conversation and
//! `chat.action` applies typed actions (submit, cancel, approval, dialog). Both travel over
//! the same private (`0o600`) inbox socket as `agent.deliver`; no raw keystrokes are involved.
//!
//! This module holds the frontend-independent wire model, validation, the duplicate-action
//! ledger and the helpers used to project transcript entries. The TUI owns the live state and
//! performs the projection (`hux-tui/src/chat.rs`).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{ApprovalOptionKind, ApprovalRequest, UiDialogKind, UiDialogRequest};
use crate::inbox::AgentMessageSender;

/// Wire protocol version spoken by `chat.snapshot` and `chat.action`.
pub const CHAT_PROTOCOL: u32 = 1;
/// Snapshot schema version.
pub const CHAT_SCHEMA: u32 = 1;
/// Default number of transcript items in a full snapshot window.
pub const DEFAULT_SNAPSHOT_LIMIT: usize = 200;
/// Hard cap on the snapshot window.
pub const MAX_SNAPSHOT_LIMIT: usize = 1000;
/// Longest accepted long-poll wait.
pub const MAX_WAIT_MS: u64 = 20_000;
/// Per-field text cap; longer strings are truncated and flagged.
pub const MAX_ITEM_TEXT_BYTES: usize = 128 * 1024;
/// Total serialized budget for snapshot items (keeld caps replies at 4 MiB).
pub const MAX_SNAPSHOT_ITEM_BYTES: usize = 2 * 1024 * 1024;
/// Remembered action ids per process for duplicate rejection.
pub const ACTION_LEDGER_CAPACITY: usize = 512;
/// Longest accepted submit text.
pub const MAX_SUBMIT_BYTES: usize = 512 * 1024;
/// Most images in one `submit_images` action.
pub const MAX_SUBMIT_IMAGES: usize = 8;
/// Largest decoded image in one `submit_images` action.
pub const MAX_SUBMIT_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// Largest combined decoded image bytes in one `submit_images` action.
pub const MAX_SUBMIT_TOTAL_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Image types `submit_images` accepts.
pub const SUBMIT_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/webp", "image/gif"];
/// Longest thumbnail edge in snapshot image refs.
pub const THUMBNAIL_MAX_EDGE: u32 = 512;
/// Largest encoded thumbnail in snapshot image refs.
pub const THUMBNAIL_MAX_BYTES: usize = 64 * 1024;
/// Most thumbnails per transcript item; later images carry `thumbnail_omitted`.
pub const MAX_THUMBNAILS_PER_ITEM: usize = 8;
const MAX_IMAGE_NAME_BYTES: usize = 128;
const MAX_ID_LEN: usize = 128;
const MAX_ACTION_ID_LEN: usize = 64;
const MAX_REASON_BYTES: usize = 4 * 1024;
const MAX_DIALOG_VALUE_BYTES: usize = 512 * 1024;
const MAX_MODEL_BYTES: usize = 256;
/// Longest accepted `command` argument string.
pub const MAX_COMMAND_ARGS_BYTES: usize = 4 * 1024;

fn valid_choice(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Machine-readable reason attached to every chat API error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatErrorReason {
    StaleSession,
    StaleEpoch,
    StaleRequest,
    UnsupportedProtocol,
    InvalidParams,
    NotStreaming,
    /// The live provider cannot take this action (e.g. image prompts).
    Unsupported,
    /// The provider refused the turn before it started.
    Rejected,
    ProviderExited,
    InboxClosed,
    /// The action needs an idle conversation (no turn, command, approval or dialog running).
    Busy,
    /// The command is not advertised in `controls.commands` for this session.
    UnsupportedCommand,
    /// The underlying TUI handler reported an error.
    CommandFailed,
}

impl ChatErrorReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StaleSession => "stale_session",
            Self::StaleEpoch => "stale_epoch",
            Self::StaleRequest => "stale_request",
            Self::UnsupportedProtocol => "unsupported_protocol",
            Self::InvalidParams => "invalid_params",
            Self::NotStreaming => "not_streaming",
            Self::Unsupported => "unsupported",
            Self::Rejected => "rejected",
            Self::ProviderExited => "provider_exited",
            Self::InboxClosed => "inbox_closed",
            Self::Busy => "busy",
            Self::UnsupportedCommand => "unsupported_command",
            Self::CommandFailed => "command_failed",
        }
    }
}

/// Chat API error; serialized as `{message: "<reason>: detail", code, data: {reason}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatError {
    pub reason: ChatErrorReason,
    pub detail: String,
}

impl ChatError {
    #[must_use]
    pub fn new(reason: ChatErrorReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }

    #[must_use]
    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new(ChatErrorReason::InvalidParams, detail)
    }

    /// JSON-RPC style error object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "message": format!("{}: {}", self.reason.as_str(), self.detail),
            "code": -32000,
            "data": { "reason": self.reason.as_str() },
        })
    }
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason.as_str(), self.detail)
    }
}

impl std::error::Error for ChatError {}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// Parameters of `chat.snapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSnapshotParams {
    #[serde(default = "default_protocol")]
    pub protocol: u32,
    #[serde(default)]
    pub pane_id: Option<String>,
    /// Expected live session; mismatch is a `stale_session` error.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Epoch the client's cache belongs to; a mismatch yields a full snapshot.
    #[serde(default)]
    pub epoch: Option<String>,
    #[serde(default)]
    pub since_revision: Option<u64>,
    /// Long-poll: wait up to this long for `revision > since_revision`.
    #[serde(default)]
    pub wait_ms: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Page older history: return items `[before_index - limit, before_index)`.
    #[serde(default)]
    pub before_index: Option<u64>,
}

const fn default_protocol() -> u32 {
    CHAT_PROTOCOL
}

impl ChatSnapshotParams {
    pub fn validate(&self) -> Result<(), ChatError> {
        check_protocol(self.protocol)?;
        if let Some(limit) = self.limit
            && limit == 0
        {
            return Err(ChatError::invalid("limit must be at least 1"));
        }
        Ok(())
    }

    #[must_use]
    pub fn effective_limit(&self) -> usize {
        self.limit
            .unwrap_or(DEFAULT_SNAPSHOT_LIMIT)
            .clamp(1, MAX_SNAPSHOT_LIMIT)
    }

    #[must_use]
    pub fn effective_wait_ms(&self) -> u64 {
        self.wait_ms.unwrap_or(0).min(MAX_WAIT_MS)
    }
}

/// Parameters of `chat.action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatActionParams {
    #[serde(default = "default_protocol")]
    pub protocol: u32,
    #[serde(default)]
    pub pane_id: Option<String>,
    pub session_id: String,
    pub epoch: String,
    pub action_id: String,
    pub action: ChatAction,
    /// Optional attribution of the remote viewer (informational only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<Value>,
}

impl ChatActionParams {
    pub fn validate(&self) -> Result<(), ChatError> {
        check_protocol(self.protocol)?;
        if self.action_id.is_empty()
            || self.action_id.len() > MAX_ACTION_ID_LEN
            || !self
                .action_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(ChatError::invalid(
                "action_id must be 1..=64 characters of [A-Za-z0-9_-]",
            ));
        }
        self.action.validate().map_err(ChatError::invalid)
    }
}

fn check_protocol(protocol: u32) -> Result<(), ChatError> {
    if protocol == CHAT_PROTOCOL {
        Ok(())
    } else {
        Err(ChatError::new(
            ChatErrorReason::UnsupportedProtocol,
            format!("protocol {protocol} is not supported (expected {CHAT_PROTOCOL})"),
        ))
    }
}

/// How a submitted text should be delivered while a turn is running.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatDelivery {
    /// Steer the running turn, start a turn when idle (Enter in the TUI).
    #[default]
    Auto,
    Steer,
    /// Run after the current turn (Alt+Enter in the TUI).
    FollowUp,
}

/// Decision shorthand for an approval when no explicit option is picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatApprovalDecision {
    AllowOnce,
    AllowSession,
    Deny,
    Cancel,
}

/// Response to a pending interactive dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "response", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatDialogResponse {
    Confirmed { confirmed: bool },
    Value { value: String },
    Cancelled,
}

/// Image attached to `submit_images`: encoded bytes only, never a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatImageInput {
    pub mime_type: String,
    /// Standard padded base64 of the encoded file.
    pub data_base64: String,
    /// Display name only; never used as a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ChatImageInput {
    /// Decoded size implied by the base64 length.
    #[must_use]
    pub fn decoded_len(&self) -> usize {
        let s = self.data_base64.as_bytes();
        let pad = s.iter().rev().take(2).filter(|&&b| b == b'=').count();
        (s.len() / 4 * 3).saturating_sub(pad)
    }

    fn check(&self) -> Result<usize, String> {
        if !SUBMIT_IMAGE_MIME_TYPES.contains(&self.mime_type.as_str()) {
            return Err(
                "mime_type must be image/png, image/jpeg, image/webp or image/gif".to_owned(),
            );
        }
        let s = self.data_base64.as_bytes();
        if s.is_empty()
            || !s.len().is_multiple_of(4)
            || !s
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        {
            return Err("data_base64 must be non-empty standard padded base64".to_owned());
        }
        let len = self.decoded_len();
        if len == 0 || len > MAX_SUBMIT_IMAGE_BYTES {
            return Err(format!("image exceeds {MAX_SUBMIT_IMAGE_BYTES} bytes"));
        }
        if self.name.as_deref().is_some_and(|n| {
            n.is_empty()
                || n.len() > MAX_IMAGE_NAME_BYTES
                || n.chars().any(|c| c.is_control() || c == '/' || c == '\\')
        }) {
            return Err(
                "name must be 1..=128 bytes without slashes or control characters".to_owned(),
            );
        }
        Ok(len)
    }
}

/// Typed action accepted by `chat.action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatAction {
    /// Send text verbatim as a user prompt (no `!bash` or `/slash` interpretation).
    Submit {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<ChatDelivery>,
    },
    /// Send images with optional text, never steered or reduced to text. Idle: starts a turn.
    /// While a turn, command or modal is active (when `capabilities.queue_images`): validated
    /// and saved now, then queued as an ordered follow-up and sent once the provider is idle.
    SubmitImages {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
        images: Vec<ChatImageInput>,
    },
    /// Abort the running turn or `!` command (Esc in the TUI). `turn` must be current.
    Cancel { turn: u64 },
    /// Resolve the pending tool approval.
    Approval {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<ChatApprovalDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Resolve the pending interactive dialog.
    Dialog {
        request_id: String,
        response: ChatDialogResponse,
    },
    /// Switch model to one of `controls.model.options[].value` (natively in place, or by
    /// restarting another provider with handoff context when the option says `handoff`).
    SetModel { model: String },
    /// Set the reasoning level to one of `controls.thinking.levels`.
    SetThinking { level: String },
    /// Run an advertised slash command (`controls.commands[].name`, no leading `/`).
    Command {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<String>,
    },
    /// Re-check providers and discover model catalogs in the background.
    RefreshModels,
    /// Read-only: list the subdirectories of an absolute, normalized directory path (for a
    /// working-directory picker). Served at any time, including while a turn streams; the
    /// result carries `directories` and is not stored in the duplicate ledger.
    ListDirectories { path: String },
    /// Move the live conversation to another working directory. Idle only. The provider
    /// restarts in the new directory inside the same Hux session (session id and epoch are
    /// kept) and receives the transcript as handoff context with the next prompt.
    SetDirectory { path: String },
}

/// Longest accepted directory path in `list_directories` / `set_directory`.
pub const MAX_DIRECTORY_PATH_BYTES: usize = 4096;
/// Most subdirectory names returned by one `list_directories`.
pub const MAX_DIRECTORY_ENTRIES: usize = 1000;
/// Most directory entries examined by one `list_directories` before giving up (`truncated`).
pub const MAX_DIRECTORY_SCAN: usize = 20_000;

/// Check that `path` is an absolute, already-normalized path: starts with `/`, no `.`/`..`
/// components, no empty components or trailing slash (except `/` itself), no control
/// characters, at most [`MAX_DIRECTORY_PATH_BYTES`].
pub fn validate_directory_path(path: &str) -> Result<(), String> {
    if path.is_empty() || path.len() > MAX_DIRECTORY_PATH_BYTES {
        return Err(format!("path must be 1..={MAX_DIRECTORY_PATH_BYTES} bytes"));
    }
    if path.chars().any(char::is_control) {
        return Err("path must not contain control characters".to_owned());
    }
    if !path.starts_with('/') {
        return Err("path must be absolute".to_owned());
    }
    if path == "/" {
        return Ok(());
    }
    if path[1..]
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(
            "path must be normalized (no '.', '..', empty components or trailing '/')".to_owned(),
        );
    }
    Ok(())
}

/// `list_directories` result (`result.directories`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDirectoryListing {
    /// Canonical (symlink-resolved) absolute path that was listed.
    pub path: String,
    /// Canonical parent directory; absent at `/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Basenames of subdirectories (symlinks to directories included), sorted; names that are
    /// not UTF-8 or contain control characters are skipped.
    pub entries: Vec<String>,
    /// More subdirectories exist than were returned (entry or scan cap hit).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Resolve a validated directory path to its canonical form and check it is a directory this
/// process can list. Never creates anything.
pub fn resolve_directory(path: &str) -> Result<std::path::PathBuf, ChatError> {
    validate_directory_path(path).map_err(ChatError::invalid)?;
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| ChatError::invalid(format!("cannot open {path}: {}", io_reason(&e))))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| ChatError::invalid(format!("cannot open {path}: {}", io_reason(&e))))?;
    if !meta.is_dir() {
        return Err(ChatError::invalid(format!("{path} is not a directory")));
    }
    if canonical
        .to_str()
        .is_none_or(|s| validate_directory_path(s).is_err())
    {
        return Err(ChatError::invalid(format!(
            "{path} resolves to a path that is not valid UTF-8 or is too long"
        )));
    }
    Ok(canonical)
}

fn io_reason(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotFound => "not found",
        std::io::ErrorKind::PermissionDenied => "permission denied",
        std::io::ErrorKind::NotADirectory => "not a directory",
        _ => "unreadable",
    }
}

/// Bounded, read-only subdirectory listing for `list_directories`. Examines at most
/// [`MAX_DIRECTORY_SCAN`] entries and returns at most [`MAX_DIRECTORY_ENTRIES`] names.
pub fn list_directory(path: &str) -> Result<ChatDirectoryListing, ChatError> {
    list_directory_bounded(path, MAX_DIRECTORY_ENTRIES, MAX_DIRECTORY_SCAN)
}

fn list_directory_bounded(
    path: &str,
    max_entries: usize,
    max_scan: usize,
) -> Result<ChatDirectoryListing, ChatError> {
    let canonical = resolve_directory(path)?;
    let reader = std::fs::read_dir(&canonical)
        .map_err(|e| ChatError::invalid(format!("cannot list {path}: {}", io_reason(&e))))?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for (scanned, entry) in reader.enumerate() {
        if scanned >= max_scan {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.chars().any(char::is_control) {
            continue;
        }
        let is_dir = match entry.file_type() {
            Ok(t) if t.is_dir() => true,
            // Follow symlinks: a link to a directory is a valid working directory.
            Ok(t) if t.is_symlink() => std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()),
            _ => false,
        };
        if !is_dir {
            continue;
        }
        if entries.len() >= max_entries {
            truncated = true;
            continue;
        }
        entries.push(name);
    }
    // Visible names first, then dot-directories; case-insensitive within each group.
    entries.sort_by(|a, b| {
        (a.starts_with('.'), a.to_lowercase(), a).cmp(&(b.starts_with('.'), b.to_lowercase(), b))
    });
    let canonical_str = canonical.to_string_lossy().into_owned();
    let parent = canonical.parent().map(|p| p.to_string_lossy().into_owned());
    Ok(ChatDirectoryListing {
        path: canonical_str,
        parent,
        entries,
        truncated,
    })
}

fn valid_request_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_LEN && id.bytes().all(|b| b.is_ascii_graphic())
}

impl ChatAction {
    /// Shape validation independent of live state.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Submit { text, .. } => {
                if text.trim().is_empty() {
                    return Err("submit text must be non-empty".to_owned());
                }
                if text.len() > MAX_SUBMIT_BYTES {
                    return Err(format!("submit text exceeds {MAX_SUBMIT_BYTES} bytes"));
                }
            }
            Self::SubmitImages { text, images } => {
                if text.len() > MAX_SUBMIT_BYTES || text.contains('\0') {
                    return Err(format!(
                        "submit text must be NUL-free and at most {MAX_SUBMIT_BYTES} bytes"
                    ));
                }
                if images.is_empty() || images.len() > MAX_SUBMIT_IMAGES {
                    return Err(format!(
                        "submit_images needs 1..={MAX_SUBMIT_IMAGES} images"
                    ));
                }
                let mut total = 0usize;
                for (i, image) in images.iter().enumerate() {
                    total += image.check().map_err(|e| format!("images[{i}]: {e}"))?;
                }
                if total > MAX_SUBMIT_TOTAL_IMAGE_BYTES {
                    return Err(format!(
                        "images exceed {MAX_SUBMIT_TOTAL_IMAGE_BYTES} bytes in total"
                    ));
                }
            }
            Self::Cancel { .. } | Self::RefreshModels => {}
            Self::ListDirectories { path } | Self::SetDirectory { path } => {
                validate_directory_path(path)?;
            }
            Self::Approval {
                request_id,
                option_id,
                decision,
                reason,
            } => {
                if !valid_request_id(request_id) {
                    return Err("request_id must be 1..=128 printable ASCII characters".to_owned());
                }
                if let Some(opt) = option_id
                    && !valid_request_id(opt)
                {
                    return Err("option_id must be 1..=128 printable ASCII characters".to_owned());
                }
                if option_id.is_none() && decision.is_none() {
                    return Err("approval needs option_id or decision".to_owned());
                }
                if reason.as_ref().is_some_and(|r| r.len() > MAX_REASON_BYTES) {
                    return Err(format!("reason exceeds {MAX_REASON_BYTES} bytes"));
                }
            }
            Self::Dialog {
                request_id,
                response,
            } => {
                if !valid_request_id(request_id) {
                    return Err("request_id must be 1..=128 printable ASCII characters".to_owned());
                }
                if let ChatDialogResponse::Value { value } = response
                    && value.len() > MAX_DIALOG_VALUE_BYTES
                {
                    return Err(format!(
                        "dialog value exceeds {MAX_DIALOG_VALUE_BYTES} bytes"
                    ));
                }
            }
            Self::SetModel { model } => {
                if !valid_choice(model, MAX_MODEL_BYTES) {
                    return Err(format!(
                        "model must be 1..={MAX_MODEL_BYTES} bytes without whitespace or control characters"
                    ));
                }
            }
            Self::SetThinking { level } => {
                if !valid_choice(level, 32) {
                    return Err("level must be 1..=32 bytes without whitespace".to_owned());
                }
            }
            Self::Command { name, args } => {
                if !valid_choice(name, MAX_ID_LEN) || name.starts_with('/') {
                    return Err(
                        "command name must be 1..=128 bytes, without a leading '/' or whitespace"
                            .to_owned(),
                    );
                }
                if let Some(args) = args
                    && (args.len() > MAX_COMMAND_ARGS_BYTES
                        || args
                            .chars()
                            .any(|c| c.is_control() && c != '\n' && c != '\t'))
                {
                    return Err(format!(
                        "command args must be at most {MAX_COMMAND_ARGS_BYTES} bytes without control characters"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Outcome of an applied action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatActionOutcome {
    /// A new turn started.
    Started,
    /// Steered into the running turn.
    Steered,
    /// Queued to run after the current turn or block.
    Queued,
    /// An extension consumed the prompt, or it failed before a turn started.
    Handled,
    /// The running turn or command was asked to stop.
    Cancelled,
    /// The pending approval or dialog was answered.
    Resolved,
    /// A setting changed or a command ran in place.
    Applied,
    /// The action replaced the live session or reset its history (`/new`, compaction into a
    /// fresh context); see `next_session_id`/`next_epoch` and refetch a full snapshot.
    SessionChanged,
    /// A read-only query answered (`list_directories`); see the result payload.
    Listed,
}

/// Result of `chat.action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatActionResult {
    pub protocol: u32,
    pub session_id: String,
    pub epoch: String,
    pub action_id: String,
    pub duplicate: bool,
    pub accepted: bool,
    pub outcome: ChatActionOutcome,
    pub revision: u64,
    pub turn: u64,
    /// Short status text the TUI showed for this action (e.g. `Model: gpt-5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// Live session after a `session_changed` outcome (`session_id`/`epoch` echo the request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_epoch: Option<String>,
    /// `list_directories` listing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directories: Option<ChatDirectoryListing>,
}

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

/// Overall conversation phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatPhase {
    Idle,
    Working,
    Blocked,
    Exited,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatStatus {
    /// Ephemeral conversation label; not a transcript item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    pub phase: ChatPhase,
    pub streaming: bool,
    pub running_bash: bool,
    pub rate_limited: bool,
    /// A provider-initiated turn (e.g. a monitor wake), not a cancellable user prompt.
    #[serde(default)]
    pub background_turn: bool,
    /// Live provider monitor badges, not arbitrary extension status or transcript text.
    #[serde(default)]
    pub monitors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatSessionInfo {
    pub title: Option<String>,
    pub provider: String,
    pub model: Option<String>,
    pub thinking_level: String,
    pub approval_mode: String,
    pub cwd: String,
    pub git_branch: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
    pub context_tokens: u64,
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatHistoryWindow {
    /// Total transcript items in this epoch.
    pub total: u64,
    /// Window start (inclusive) for full snapshots; for deltas, the lowest changed index.
    pub start: u64,
    /// Window end (exclusive).
    pub end: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatQueuedAgentMessage {
    pub from: AgentMessageSender,
    pub body: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatQueue {
    pub steering: Vec<String>,
    /// Local follow-ups in send order. An image follow-up is labelled `[N images] text`.
    pub follow_ups: Vec<String>,
    pub agent_messages: Vec<ChatQueuedAgentMessage>,
    /// Images each `follow_ups` entry carries (same length and order; 0 for text). Omitted
    /// when no queued follow-up carries images.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_up_images: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatApprovalOption {
    pub id: String,
    pub label: String,
    pub kind: ApprovalOptionKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatPendingApproval {
    pub request_id: String,
    pub title: String,
    pub tool_name: Option<String>,
    pub detail: Option<String>,
    pub raw_input: Option<Value>,
    pub options: Vec<ChatApprovalOption>,
}

impl From<&ApprovalRequest> for ChatPendingApproval {
    fn from(req: &ApprovalRequest) -> Self {
        Self {
            request_id: req.request_id.clone(),
            title: req.title.clone(),
            tool_name: req.tool_name.clone(),
            detail: req.detail.clone(),
            raw_input: req.raw_input.clone(),
            options: req
                .options
                .iter()
                .map(|o| ChatApprovalOption {
                    id: o.id.clone(),
                    label: o.label.clone(),
                    kind: o.kind,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatPendingDialog {
    pub request_id: String,
    pub kind: UiDialogKind,
    pub title: String,
    pub message: Option<String>,
    pub options: Vec<String>,
    pub placeholder: Option<String>,
    pub prefill: Option<String>,
}

impl From<&UiDialogRequest> for ChatPendingDialog {
    fn from(req: &UiDialogRequest) -> Self {
        Self {
            request_id: req.request_id.clone(),
            kind: req.kind,
            title: req.title.clone(),
            message: req.message.clone(),
            options: req.options.clone(),
            placeholder: req.placeholder.clone(),
            prefill: req.prefill.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatPending {
    pub approval: Option<ChatPendingApproval>,
    pub dialog: Option<ChatPendingDialog>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSubagent {
    pub pane_id: String,
    pub title: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub worktree: String,
    pub branch: String,
    pub status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCapabilities {
    pub submit: bool,
    pub cancel: bool,
    pub steer: bool,
    pub approvals: bool,
    pub dialogs: bool,
    /// `submit_images` is supported by this Hux and the live provider.
    #[serde(default)]
    pub images: bool,
    /// `submit_images` is also accepted while a turn is active and queued as a follow-up.
    #[serde(default)]
    pub queue_images: bool,
    /// `set_model` / `refresh_models` are served (see `controls.model`).
    pub set_model: bool,
    /// `set_thinking` is served (see `controls.thinking`).
    pub set_thinking: bool,
    /// `command` is served for `controls.commands`.
    pub commands: bool,
    /// `list_directories` / `set_directory` are served.
    #[serde(default)]
    pub directories: bool,
}

/// How choosing a model option takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatModelSwitch {
    /// Same provider: the running session switches model natively.
    InPlace,
    /// Another provider: the provider process restarts inside the same Hux session and
    /// receives the transcript as handoff context (session id and epoch are kept).
    Handoff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelOption {
    /// Value to send as `set_model.model` (`<provider>:<model id>`).
    pub value: String,
    pub label: String,
    pub name: String,
    pub provider: String,
    /// Upstream group for routed providers (e.g. `ai-router` in `ai-router/claude-opus-5-5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    pub active: bool,
    pub switch: ChatModelSwitch,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelControls {
    /// Active option value (`<provider>:<model id>`), when known.
    pub current: Option<String>,
    /// Active concrete provider.
    pub provider: Option<String>,
    /// Providers whose catalogs are still being discovered.
    pub discovering: Vec<String>,
    /// Providers whose discovery failed.
    pub unavailable: Vec<String>,
    pub options: Vec<ChatModelOption>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatThinkingControls {
    pub current: String,
    pub levels: Vec<String>,
}

/// Argument shape of a slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatCommandArgs {
    None,
    Optional,
    Required,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCommand {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub args: ChatCommandArgs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arg_hint: Option<String>,
    /// `builtin`, `prompt`, `skill`, `extension` or `provider`.
    pub source: String,
    /// Rejected with `busy` while a turn, command, approval or dialog is running.
    pub idle_only: bool,
}

/// Discoverable choices for native pickers. Sent on full snapshots and on deltas whose
/// `since_revision` predates `rev`; when absent, keep the previously received controls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatControls {
    /// Snapshot revision at which the controls last changed.
    pub rev: u64,
    pub model: ChatModelControls,
    pub thinking: ChatThinkingControls,
    pub commands: Vec<ChatCommand>,
}

/// Severity of a notice line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatNoticeLevel {
    Info,
    Warning,
    Error,
    Muted,
}

/// Why an image ref carries no thumbnail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatThumbnailOmitted {
    /// More than [`MAX_THUMBNAILS_PER_ITEM`] images in the item.
    TooMany,
    /// The image could not be decoded.
    Undecodable,
    /// No encoding fit [`THUMBNAIL_MAX_BYTES`], or the source exceeds decode bounds.
    TooLarge,
}

/// Small preview of an image, safe to embed in snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatThumbnail {
    /// `image/png` or `image/jpeg`.
    pub mime_type: String,
    pub data_base64: String,
    pub width: u32,
    pub height: u32,
}

/// Image in a user message or tool result. `path` is on the Hux host: display only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatImageRef {
    pub mime_type: String,
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Encoded size of the image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<ChatThumbnail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_omitted: Option<ChatThumbnailOmitted>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEditHunk {
    pub old_text: String,
    pub new_text: String,
}

/// File change normalized from an edit or write tool's input across providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEdit {
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<ChatEditHunk>,
    /// Full new contents for write/create tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// One transcript entry. `index` is stable within an epoch; `rev` is the snapshot revision at
/// which the entry last changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatItem {
    /// Unix seconds for a conversation message; absent for untimed history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<u64>,
    pub index: u64,
    pub rev: u64,
    #[serde(flatten)]
    pub body: ChatItemBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChatItemBody {
    User {
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        text_truncated: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ChatImageRef>,
    },
    AgentMessage {
        from: AgentMessageSender,
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        text_truncated: bool,
    },
    Assistant {
        provider: String,
        model: Option<String>,
        text: String,
        thinking: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        text_truncated: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        thinking_truncated: bool,
    },
    Tool {
        tool_id: String,
        title: String,
        tool_kind: Option<String>,
        status: crate::events::ToolCallStatus,
        input: Option<Value>,
        output: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        input_truncated: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        output_truncated: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ChatImageRef>,
        edit: Option<ChatEdit>,
    },
    Bash {
        command: String,
        output: String,
        exit_code: Option<i32>,
        excluded_from_context: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        output_truncated: bool,
    },
    Subagent(ChatSubagent),
    Notice {
        level: ChatNoticeLevel,
        text: String,
    },
    /// The `/hotkeys` reference table (static; renderers may show their own help).
    Hotkeys,
}

/// Result of `chat.snapshot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatSnapshot {
    pub protocol: u32,
    pub schema: u32,
    pub pane_id: String,
    pub session_id: String,
    pub epoch: String,
    pub revision: u64,
    /// `true`: `items` is a complete window `[history.start, history.end)`.
    /// `false`: `items` holds only entries changed after `since_revision`.
    pub full: bool,
    /// Nothing changed since `since_revision`; `items` is empty.
    pub unchanged: bool,
    /// The presenter view, not the full transcript shown by /details.
    #[serde(default)]
    pub conversation: bool,
    pub turn: u64,
    pub status: ChatStatus,
    pub session: ChatSessionInfo,
    pub usage: ChatUsage,
    pub history: ChatHistoryWindow,
    pub items: Vec<ChatItem>,
    pub queue: ChatQueue,
    pub pending: ChatPending,
    pub subagents: Vec<ChatSubagent>,
    pub capabilities: ChatCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<ChatControls>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Keep at most `max` bytes from the start of `text` (on a char boundary).
#[must_use]
pub fn truncate_head(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    let end = text.floor_char_boundary(max);
    (text[..end].to_owned(), true)
}

/// Keep at most `max` bytes from the end of `text` (on a char boundary).
#[must_use]
pub fn truncate_tail(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    let start = text.ceil_char_boundary(text.len() - max);
    (text[start..].to_owned(), true)
}

fn str_field<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
}

const PATH_KEYS: [&str; 4] = ["path", "file_path", "filePath", "file"];
const OLD_KEYS: [&str; 4] = ["oldText", "old_string", "old_str", "old_text"];
const NEW_KEYS: [&str; 4] = ["newText", "new_string", "new_str", "new_text"];
const CONTENT_KEYS: [&str; 3] = ["content", "contents", "file_text"];

/// Normalize an edit/write tool call's input (Pi, Claude, Codex, ACP shapes) into a
/// [`ChatEdit`]. Returns `None` for tools that are not file changes.
#[must_use]
pub fn normalize_edit(title: &str, kind: Option<&str>, input: Option<&Value>) -> Option<ChatEdit> {
    let input = input?;
    let lowered_title = title.to_ascii_lowercase();
    let kind = kind.map(str::to_ascii_lowercase);
    let edit_like = matches!(kind.as_deref(), Some("edit" | "write" | "delete" | "move"))
        || ["edit", "write", "multiedit", "str_replace", "create"]
            .iter()
            .any(|needle| lowered_title.contains(needle));
    if !edit_like {
        return None;
    }
    let path = str_field(input, &PATH_KEYS).map(str::to_owned);
    let mut truncated = false;
    let mut hunk = |old: &str, new: &str| {
        let (old_text, a) = truncate_head(old, MAX_ITEM_TEXT_BYTES / 2);
        let (new_text, b) = truncate_head(new, MAX_ITEM_TEXT_BYTES / 2);
        truncated |= a || b;
        ChatEditHunk { old_text, new_text }
    };
    let mut edits = Vec::new();
    if let Some(list) = input.get("edits").and_then(Value::as_array) {
        for e in list {
            if let (Some(old), Some(new)) = (str_field(e, &OLD_KEYS), str_field(e, &NEW_KEYS)) {
                edits.push(hunk(old, new));
            }
        }
    } else if let (Some(old), Some(new)) =
        (str_field(input, &OLD_KEYS), str_field(input, &NEW_KEYS))
    {
        edits.push(hunk(old, new));
    }
    let content = if edits.is_empty() {
        str_field(input, &CONTENT_KEYS).map(|c| {
            let (c, t) = truncate_head(c, MAX_ITEM_TEXT_BYTES);
            truncated |= t;
            c
        })
    } else {
        None
    };
    if path.is_none() && edits.is_empty() && content.is_none() {
        return None;
    }
    Some(ChatEdit {
        path,
        edits,
        content,
        truncated,
    })
}

/// Bound a JSON tool input: values whose serialized form exceeds the cap become a truncated
/// string preview.
#[must_use]
pub fn bound_json(value: &Value, max: usize) -> (Value, bool) {
    let rendered = value.to_string();
    if rendered.len() <= max {
        (value.clone(), false)
    } else {
        let (head, _) = truncate_head(&rendered, max);
        (Value::String(head), true)
    }
}

/// Bounded memory of applied `action_id`s and their results for duplicate rejection.
#[derive(Debug, Default)]
pub struct ActionLedger {
    entries: VecDeque<(String, ChatActionResult)>,
}

impl ActionLedger {
    /// Stored result for an already applied action id.
    #[must_use]
    pub fn get(&self, action_id: &str) -> Option<&ChatActionResult> {
        self.entries
            .iter()
            .find(|(id, _)| id == action_id)
            .map(|(_, res)| res)
    }

    pub fn record(&mut self, result: ChatActionResult) {
        if self.get(&result.action_id).is_some() {
            return;
        }
        if self.entries.len() >= ACTION_LEDGER_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back((result.action_id.clone(), result));
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn directory_paths_must_be_absolute_and_normalized() {
        use super::validate_directory_path as v;
        assert!(v("/").is_ok() && v("/home/a b/c").is_ok());
        for bad in [
            "",
            "rel",
            "./x",
            "/a/",
            "/a//b",
            "/a/./b",
            "/a/../b",
            "/..",
            "/a\nb",
            "/a\u{1b}b",
        ] {
            assert!(v(bad).is_err(), "{bad:?}");
        }
        assert!(v(&format!("/{}", "a".repeat(super::MAX_DIRECTORY_PATH_BYTES))).is_err());
        let act: super::ChatAction =
            serde_json::from_value(serde_json::json!({"type":"set_directory","path":"/tmp"}))
                .unwrap();
        assert!(act.validate().is_ok());
        let act: super::ChatAction =
            serde_json::from_value(serde_json::json!({"type":"list_directories","path":"tmp"}))
                .unwrap();
        assert!(act.validate().is_err());
        assert!(
            serde_json::from_value::<super::ChatAction>(
                serde_json::json!({"type":"list_directories","path":"/","extra":1})
            )
            .is_err()
        );
    }

    #[test]
    fn lists_subdirectories_bounded_sorted_and_canonical() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        for d in ["beta", "Alpha", ".hidden", "gamma"] {
            std::fs::create_dir(root.join(d)).unwrap();
        }
        std::fs::write(root.join("file.txt"), "x").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("beta"), root.join("link")).unwrap();
            std::os::unix::fs::symlink(root.join("file.txt"), root.join("flink")).unwrap();
            std::os::unix::fs::symlink(root.join("missing"), root.join("dangling")).unwrap();
        }
        let root_s = root.to_str().unwrap();
        let l = super::list_directory(root_s).unwrap();
        assert_eq!(l.path, root_s);
        assert_eq!(l.parent.as_deref(), root.parent().and_then(|p| p.to_str()));
        #[cfg(unix)]
        assert_eq!(l.entries, ["Alpha", "beta", "gamma", "link", ".hidden"]);
        assert!(!l.truncated);
        // Through a symlink, the canonical target is reported.
        #[cfg(unix)]
        assert_eq!(
            super::list_directory(&format!("{root_s}/link"))
                .unwrap()
                .path,
            format!("{root_s}/beta")
        );
        let capped = super::list_directory_bounded(root_s, 2, 100).unwrap();
        assert_eq!(capped.entries.len(), 2);
        assert!(capped.truncated);
        assert!(
            super::list_directory_bounded(root_s, 100, 1)
                .unwrap()
                .truncated
        );
        assert_eq!(
            super::list_directory(&format!("{root_s}/file.txt"))
                .unwrap_err()
                .reason,
            super::ChatErrorReason::InvalidParams
        );
        assert!(super::list_directory(&format!("{root_s}/nope")).is_err());
        let top = super::list_directory("/").unwrap();
        assert_eq!(top.parent, None);
        // Never serializes `truncated: false` or a missing parent.
        let json = serde_json::to_value(&top).unwrap();
        assert!(json.get("parent").is_none());
    }
    use super::*;
    use serde_json::json;

    #[test]
    fn action_wire_shapes_match_keel_wire() {
        let submit: ChatAction =
            serde_json::from_value(json!({"type":"submit","text":"hi","delivery":"follow_up"}))
                .unwrap();
        assert_eq!(
            submit,
            ChatAction::Submit {
                text: "hi".into(),
                delivery: Some(ChatDelivery::FollowUp)
            }
        );
        let cancel: ChatAction = serde_json::from_value(json!({"type":"cancel","turn":3})).unwrap();
        assert_eq!(cancel, ChatAction::Cancel { turn: 3 });
        let approval: ChatAction = serde_json::from_value(
            json!({"type":"approval","request_id":"r1","decision":"allow_session"}),
        )
        .unwrap();
        assert!(matches!(
            approval,
            ChatAction::Approval {
                decision: Some(ChatApprovalDecision::AllowSession),
                ..
            }
        ));
        let dialog: ChatAction = serde_json::from_value(
            json!({"type":"dialog","request_id":"d1","response":{"response":"value","value":"b"}}),
        )
        .unwrap();
        assert_eq!(
            dialog,
            ChatAction::Dialog {
                request_id: "d1".into(),
                response: ChatDialogResponse::Value { value: "b".into() }
            }
        );
        assert!(
            serde_json::from_value::<ChatAction>(
                json!({"type":"submit","text":"x","keys":"\u{1b}"})
            )
            .is_err(),
            "unknown fields (raw keystrokes) are rejected"
        );
        assert!(serde_json::from_value::<ChatAction>(json!({"type":"set_approval"})).is_err());
    }

    #[test]
    fn action_params_validation() {
        let mut params = ChatActionParams {
            protocol: 1,
            pane_id: None,
            session_id: "s".into(),
            epoch: "e".into(),
            action_id: "ok_id-1".into(),
            action: ChatAction::Submit {
                text: "hello".into(),
                delivery: None,
            },
            client: None,
        };
        assert!(params.validate().is_ok());
        params.action_id = "bad id".into();
        assert_eq!(
            params.validate().unwrap_err().reason,
            ChatErrorReason::InvalidParams
        );
        params.action_id = "x".into();
        params.protocol = 2;
        assert_eq!(
            params.validate().unwrap_err().reason,
            ChatErrorReason::UnsupportedProtocol
        );
        params.protocol = 1;
        params.action = ChatAction::Submit {
            text: "   ".into(),
            delivery: None,
        };
        assert!(params.validate().is_err());
        params.action = ChatAction::Approval {
            request_id: "r".into(),
            option_id: None,
            decision: None,
            reason: None,
        };
        assert!(params.validate().is_err());
    }

    #[test]
    fn error_message_starts_with_reason() {
        let err = ChatError::new(ChatErrorReason::StaleEpoch, "epoch changed");
        let v = err.to_json();
        assert_eq!(v["message"], "stale_epoch: epoch changed");
        assert_eq!(v["data"]["reason"], "stale_epoch");
    }

    #[test]
    fn normalizes_edits_across_providers() {
        let pi = normalize_edit(
            "edit",
            Some("edit"),
            Some(&json!({"path":"a.rs","edits":[{"oldText":"a","newText":"b"}]})),
        )
        .unwrap();
        assert_eq!(pi.path.as_deref(), Some("a.rs"));
        assert_eq!(pi.edits.len(), 1);
        let claude = normalize_edit(
            "Edit",
            None,
            Some(&json!({"file_path":"b.rs","old_string":"x","new_string":"y"})),
        )
        .unwrap();
        assert_eq!(claude.edits[0].new_text, "y");
        let write = normalize_edit(
            "Write",
            None,
            Some(&json!({"file_path":"c.rs","content":"fn main(){}"})),
        )
        .unwrap();
        assert_eq!(write.content.as_deref(), Some("fn main(){}"));
        assert!(normalize_edit("bash", Some("execute"), Some(&json!({"command":"ls"}))).is_none());
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        let s = "héllo wörld";
        let (h, t) = truncate_head(s, 2);
        assert!(t);
        assert_eq!(h, "h");
        let (tail, t) = truncate_tail(s, 3);
        assert!(t);
        assert!(s.ends_with(&tail));
    }

    #[test]
    fn ledger_is_bounded_and_dedups() {
        let mut ledger = ActionLedger::default();
        for i in 0..(ACTION_LEDGER_CAPACITY + 10) {
            ledger.record(ChatActionResult {
                directories: None,
                protocol: 1,
                session_id: "s".into(),
                epoch: "e".into(),
                action_id: format!("a{i}"),
                duplicate: false,
                accepted: true,
                outcome: ChatActionOutcome::Started,
                revision: i as u64,
                turn: 1,
                notice: None,
                next_session_id: None,
                next_epoch: None,
            });
        }
        assert_eq!(ledger.len(), ACTION_LEDGER_CAPACITY);
        assert!(ledger.get("a0").is_none());
        assert!(
            ledger
                .get(&format!("a{}", ACTION_LEDGER_CAPACITY + 9))
                .is_some()
        );
    }
}
