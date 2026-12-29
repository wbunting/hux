//! Structured per-pane Unix socket inbox for cross-pane / cross-host agent messaging.
//!
//! When `hux` runs inside a Keel/Herdr pane (`HERDR_ENV=1`, `HERDR_SOCKET_PATH`,
//! `HERDR_PANE_ID`), it binds a private (`0o600`) Unix socket alongside `herdr.sock`
//! (e.g. `$XDG_RUNTIME_DIR/keel/agent-<pane_id>.sock`) and registers it with `keeld`.
//! Incoming `agent.deliver` JSON-RPC requests arrive here directly, bypassing raw PTY
//! keystrokes so turns, approval modals, and TUI state are never corrupted.
//!
//! The same socket serves the live conversation API (`chat.snapshot`, `chat.action`, see
//! [`crate::chat`]). Snapshot long-polls wait here on a revision watch so the frontend loop is
//! only asked to build a snapshot once something changed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::chat::{
    ChatActionParams, ChatActionResult, ChatError, ChatErrorReason, ChatSnapshot, ChatSnapshotParams,
};

/// Largest request line other than `chat.action`.
const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Largest `chat.action` line: `submit_images` carries up to 5 MiB of images as base64.
const MAX_CHAT_ACTION_FRAME_BYTES: usize = 8 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const CHANNEL_CAPACITY: usize = 64;

/// Structured sender metadata included in `agent.deliver` requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessageSender {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl AgentMessageSender {
    /// Human-readable sender label for TUI badges and queued-turn indicators.
    #[must_use]
    pub fn badge_label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(title) = self.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(title.to_owned());
        }
        let loc = match (
            self.host.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            self.pane_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(h), Some(p)) => {
                let short = &p[p.len().saturating_sub(6)..];
                Some(format!("{h}:{short}"))
            }
            (None, Some(p)) => {
                let short = &p[p.len().saturating_sub(6)..];
                Some(short.to_owned())
            }
            (Some(h), None) => Some(h.to_owned()),
            (None, None) => None,
        };
        if let Some(loc) = loc {
            parts.push(loc);
        }
        if let Some(cwd) = self.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(cwd.to_owned());
        }
        if parts.is_empty() {
            "agent".to_owned()
        } else {
            parts.join(" · ")
        }
    }
}

/// Requested delivery mode for `agent.deliver`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    Auto,
    Steer,
    Queue,
}

/// Actual delivery outcome returned by `agent.deliver`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    Started,
    Steered,
    Queued,
}

impl DeliveryOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Steered => "steered",
            Self::Queued => "queued",
        }
    }
}

/// Payload for an `agent.deliver` JSON-RPC request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDeliverRequest {
    #[serde(default)]
    pub from: AgentMessageSender,
    pub body: String,
    #[serde(default)]
    pub mode: DeliveryMode,
}

/// Result returned by `agent.deliver`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDeliverResult {
    pub pane_id: String,
    pub session_id: String,
    pub delivery: DeliveryOutcome,
}

/// Delivered inbox request paired with its response channel for the TUI event loop.
pub struct IncomingAgentMessage {
    pub request: AgentDeliverRequest,
    pub reply_tx: oneshot::Sender<std::result::Result<AgentDeliverResult, String>>,
}

/// `chat.snapshot` request handed to the frontend loop.
pub struct IncomingChatSnapshot {
    pub params: ChatSnapshotParams,
    pub reply_tx: oneshot::Sender<std::result::Result<ChatSnapshot, ChatError>>,
}

/// `chat.action` request handed to the frontend loop.
pub struct IncomingChatAction {
    pub params: ChatActionParams,
    pub reply_tx: oneshot::Sender<std::result::Result<ChatActionResult, ChatError>>,
}

/// Any request received on the inbox socket.
pub enum InboxRequest {
    Deliver(IncomingAgentMessage),
    ChatSnapshot(IncomingChatSnapshot),
    ChatAction(IncomingChatAction),
}

/// Latest published conversation revision, used to answer snapshot long-polls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ChatRevision {
    epoch: String,
    revision: u64,
}

/// Escape an XML attribute value safely (no unescaped quotes, angle brackets, or newlines).
fn escape_xml_attr(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape_xml_attr(val: &str) -> String {
    val.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Wrap an incoming agent handoff body in `<message_from_pane ...>...</message_from_pane>`
/// so the model clearly distinguishes structured agent messages from human user input and
/// can reply back by `pane_id`.
#[must_use]
pub fn format_pane_message(from: &AgentMessageSender, body: &str) -> String {
    let host = escape_xml_attr(from.host.as_deref().unwrap_or(""));
    let pane_id = escape_xml_attr(from.pane_id.as_deref().unwrap_or(""));
    let cwd = escape_xml_attr(from.cwd.as_deref().unwrap_or(""));
    let title = escape_xml_attr(from.title.as_deref().unwrap_or(""));
    let session_attr = from
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" session=\"{}\"", escape_xml_attr(s)))
        .unwrap_or_default();
    let trimmed_body = body.trim_end_matches('\n');
    format!(
        "<message_from_pane host=\"{host}\" pane_id=\"{pane_id}\" cwd=\"{cwd}\" title=\"{title}\"{session_attr}>\n{trimmed_body}\n</message_from_pane>"
    )
}

/// Parse a `<message_from_pane ...>\n...\n</message_from_pane>` envelope back into
/// `(AgentMessageSender, body)` for clean TUI rendering when reloading persisted sessions.
#[must_use]
pub fn parse_pane_message(raw: &str) -> Option<(AgentMessageSender, String)> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("<message_from_pane")?;
    let body_with_close = rest.strip_suffix("</message_from_pane>")?;
    let (attr_part, inner) = body_with_close.split_once('>')?;
    let body = inner
        .strip_prefix('\n')
        .unwrap_or(inner)
        .strip_suffix('\n')
        .unwrap_or(inner)
        .to_owned();

    let mut sender = AgentMessageSender::default();
    let mut cursor = attr_part.trim();
    while !cursor.is_empty() {
        let eq = cursor.find('=')?;
        let key = cursor[..eq].trim();
        let after_eq = cursor[eq + 1..].trim_start();
        let quoted = after_eq.strip_prefix('"')?;
        let end_quote = quoted.find('"')?;
        let raw_val = &quoted[..end_quote];
        let val = unescape_xml_attr(raw_val);
        let opt = (!val.is_empty()).then_some(val);
        match key {
            "host" => sender.host = opt,
            "pane_id" => sender.pane_id = opt,
            "session" => sender.session = opt,
            "cwd" => sender.cwd = opt,
            "title" => sender.title = opt,
            _ => {}
        }
        cursor = quoted[end_quote + 1..].trim_start();
    }

    Some((sender, body))
}

/// Derive the per-pane inbox socket path alongside `herdr.sock`
/// (e.g. `$XDG_RUNTIME_DIR/keel/agent-<pane_id>.sock`).
#[must_use]
pub fn inbox_socket_path_for(herdr_socket: &Path, pane_id: &str) -> PathBuf {
    let sanitized: String = pane_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    let slug = if sanitized.is_empty() {
        "pane"
    } else {
        sanitized.as_str()
    };
    herdr_socket
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("agent-{slug}.sock"))
}

/// Active Unix-domain inbox listener owned by a running `hux` instance.
pub struct AgentInbox {
    path: PathBuf,
    rx: mpsc::Receiver<InboxRequest>,
    chat_rev: watch::Sender<ChatRevision>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl std::fmt::Debug for AgentInbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentInbox")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl AgentInbox {
    /// Bind a private (`0o600`) Unix socket at `path` and start accepting `agent.deliver` RPCs.
    #[cfg(unix)]
    pub fn bind(path: PathBuf) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        let listener = tokio::net::UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let (chat_rev, _) = watch::channel(ChatRevision::default());
        let rev_rx = chat_rev.subscribe();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _)) => {
                                let tx = tx.clone();
                                let rev_rx = rev_rx.clone();
                                tokio::spawn(async move {
                                    handle_connection(stream, tx, rev_rx).await;
                                });
                            }
                            Err(err) => {
                                tracing::debug!(%err, "agent inbox accept failed");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            path,
            rx,
            chat_rev,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    /// Bind an inbox listener (unsupported on non-Unix platforms).
    #[cfg(not(unix))]
    pub fn bind(_path: PathBuf) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "agent inbox unix socket is only supported on Unix platforms",
        ))
    }

    /// Filesystem path of this inbox's Unix socket.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// Receive the next incoming request (`agent.deliver`, `chat.snapshot` or `chat.action`).
    pub async fn recv(&mut self) -> Option<InboxRequest> {
        self.rx.recv().await
    }

    /// Publish the current conversation epoch and revision; wakes waiting snapshot long-polls.
    pub fn publish_chat_revision(&self, epoch: &str, revision: u64) {
        self.chat_rev.send_if_modified(|cur| {
            if cur.epoch == epoch && cur.revision == revision {
                false
            } else {
                epoch.clone_into(&mut cur.epoch);
                cur.revision = revision;
                true
            }
        });
    }

    /// Explicitly shut down the listener and remove its socket file.
    pub fn close(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for AgentInbox {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
async fn handle_connection(
    mut stream: tokio::net::UnixStream,
    tx: mpsc::Sender<InboxRequest>,
    rev_rx: watch::Receiver<ChatRevision>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let (read_half, mut write_half) = stream.split();
    let mut reader = BufReader::new(read_half.take(MAX_CHAT_ACTION_FRAME_BYTES as u64));
    let mut line = String::new();
    let Ok(Ok(n)) = tokio::time::timeout(READ_TIMEOUT, reader.read_line(&mut line)).await else {
        return;
    };
    if n == 0 || !line.ends_with('\n') {
        return;
    }

    let msg: Value = match serde_json::from_str(line.trim()) {
        Ok(v) => v,
        Err(err) => {
            let reply = json!({
                "id": Value::Null,
                "error": { "message": format!("invalid json: {err}") }
            });
            let _ = write_reply(&mut write_half, &reply).await;
            return;
        }
    };
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    if method != "chat.action" && n > MAX_FRAME_BYTES {
        let reply = json!({
            "id": id,
            "error": { "message": format!("{method} request exceeds {MAX_FRAME_BYTES} bytes") }
        });
        let _ = write_reply(&mut write_half, &reply).await;
        return;
    }
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    match method {
        "chat.snapshot" => {
            let reply = handle_chat_snapshot(params, &tx, rev_rx).await;
            let _ = write_reply(&mut write_half, &rpc_reply(&id, reply)).await;
            return;
        }
        "chat.action" => {
            let reply = handle_chat_action(params, &tx).await;
            let _ = write_reply(&mut write_half, &rpc_reply(&id, reply)).await;
            return;
        }
        _ => {}
    }
    if method != "agent.deliver" {
        let reply = json!({
            "id": id,
            "error": { "message": format!("unsupported inbox method: {method}") }
        });
        let _ = write_reply(&mut write_half, &reply).await;
        return;
    }

    let req: AgentDeliverRequest = match serde_json::from_value(params) {
        Ok(r) => r,
        Err(err) => {
            let reply = json!({
                "id": id,
                "error": { "message": format!("invalid agent.deliver params: {err}") }
            });
            let _ = write_reply(&mut write_half, &reply).await;
            return;
        }
    };
    if req.body.trim().is_empty() {
        let reply = json!({
            "id": id,
            "error": { "message": "agent.deliver body must be non-empty" }
        });
        let _ = write_reply(&mut write_half, &reply).await;
        return;
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    if tx
        .send(InboxRequest::Deliver(IncomingAgentMessage {
            request: req,
            reply_tx,
        }))
        .await
        .is_err()
    {
        let reply = json!({
            "id": id,
            "error": { "message": "agent inbox is shutting down" }
        });
        let _ = write_reply(&mut write_half, &reply).await;
        return;
    }

    let outcome = match tokio::time::timeout(REPLY_TIMEOUT, reply_rx).await {
        Ok(Ok(Ok(res))) => json!({ "id": id, "result": res }),
        Ok(Ok(Err(err))) => json!({ "id": id, "error": { "message": err } }),
        Ok(Err(_)) => json!({ "id": id, "error": { "message": "agent dropped delivery request" } }),
        Err(_) => json!({ "id": id, "error": { "message": "agent timed out handling delivery" } }),
    };
    let _ = write_reply(&mut write_half, &outcome).await;
}

fn rpc_reply(id: &Value, reply: std::result::Result<Value, ChatError>) -> Value {
    match reply {
        Ok(result) => json!({ "id": id, "result": result }),
        Err(err) => json!({ "id": id, "error": err.to_json() }),
    }
}

fn closed() -> ChatError {
    ChatError::new(ChatErrorReason::InboxClosed, "agent inbox is shutting down")
}

async fn await_reply<T: Serialize>(
    rx: oneshot::Receiver<std::result::Result<T, ChatError>>,
) -> std::result::Result<Value, ChatError> {
    match tokio::time::timeout(REPLY_TIMEOUT, rx).await {
        Ok(Ok(Ok(res))) => serde_json::to_value(res)
            .map_err(|e| ChatError::invalid(format!("failed to encode result: {e}"))),
        Ok(Ok(Err(err))) => Err(err),
        Ok(Err(_)) => Err(closed()),
        Err(_) => Err(ChatError::new(
            ChatErrorReason::InboxClosed,
            "agent timed out handling chat request",
        )),
    }
}

#[cfg(unix)]
async fn handle_chat_snapshot(
    params: Value,
    tx: &mpsc::Sender<InboxRequest>,
    mut rev_rx: watch::Receiver<ChatRevision>,
) -> std::result::Result<Value, ChatError> {
    let params: ChatSnapshotParams = serde_json::from_value(params)
        .map_err(|e| ChatError::invalid(format!("invalid chat.snapshot params: {e}")))?;
    params.validate()?;

    // Long-poll: hold the connection until the revision moves past `since_revision` (or the
    // epoch changes) so idle viewers cost nothing in the frontend loop.
    let wait = params.effective_wait_ms();
    if wait > 0
        && let (Some(epoch), Some(since)) = (params.epoch.clone(), params.since_revision)
    {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait);
        loop {
            {
                let cur = rev_rx.borrow_and_update();
                if cur.epoch.is_empty() || cur.epoch != epoch || cur.revision > since {
                    break;
                }
            }
            match tokio::time::timeout_at(deadline, rev_rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err(closed()),
                Err(_) => break,
            }
        }
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    tx.send(InboxRequest::ChatSnapshot(IncomingChatSnapshot { params, reply_tx }))
        .await
        .map_err(|_| closed())?;
    await_reply(reply_rx).await
}

#[cfg(unix)]
async fn handle_chat_action(
    params: Value,
    tx: &mpsc::Sender<InboxRequest>,
) -> std::result::Result<Value, ChatError> {
    // Check the protocol first so a future version gets `unsupported_protocol`, not a parse error.
    if let Some(protocol) = params.get("protocol").and_then(Value::as_u64)
        && protocol != u64::from(crate::chat::CHAT_PROTOCOL)
    {
        return Err(ChatError::new(
            ChatErrorReason::UnsupportedProtocol,
            format!("protocol {protocol} is not supported"),
        ));
    }
    let params: ChatActionParams = serde_json::from_value(params)
        .map_err(|e| ChatError::invalid(format!("invalid chat.action params: {e}")))?;
    params.validate()?;
    let (reply_tx, reply_rx) = oneshot::channel();
    tx.send(InboxRequest::ChatAction(IncomingChatAction { params, reply_tx }))
        .await
        .map_err(|_| closed())?;
    await_reply(reply_rx).await
}

#[cfg(unix)]
async fn write_reply(
    writer: &mut tokio::net::unix::WriteHalf<'_>,
    value: &Value,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut bytes = serde_json::to_vec(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_message_envelope_roundtrips_with_xml_escaping() {
        let sender = AgentMessageSender {
            host: Some("artix".to_owned()),
            pane_id: Some("abc123def456".to_owned()),
            session: Some("sess-9".to_owned()),
            cwd: Some("/srv/other \"repo\" & <dir>".to_owned()),
            title: Some("Coordinator\nLine2".to_owned()),
        };
        let body = "Build failed on target/x.\nPlease inspect <error> & fix.";
        let wrapped = format_pane_message(&sender, body);
        assert!(wrapped.starts_with("<message_from_pane host=\"artix\" pane_id=\"abc123def456\""));
        assert!(wrapped.ends_with("\n</message_from_pane>"));
        assert!(wrapped.contains("&quot;repo&quot; &amp; &lt;dir&gt;"));

        let (parsed_sender, parsed_body) =
            parse_pane_message(&wrapped).expect("should parse wrapped message");
        assert_eq!(parsed_sender.host.as_deref(), Some("artix"));
        assert_eq!(parsed_sender.pane_id.as_deref(), Some("abc123def456"));
        assert_eq!(parsed_sender.session.as_deref(), Some("sess-9"));
        assert_eq!(
            parsed_sender.cwd.as_deref(),
            Some("/srv/other \"repo\" & <dir>")
        );
        assert_eq!(parsed_sender.title.as_deref(), Some("Coordinator Line2"));
        assert_eq!(parsed_body, body);
    }

    #[test]
    fn inbox_socket_path_sanitizes_pane_id() {
        let p = inbox_socket_path_for(Path::new("/run/user/1000/keel/herdr.sock"), "../evil:id/1");
        assert_eq!(
            p,
            PathBuf::from("/run/user/1000/keel/agent-evilid1.sock")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inbox_socket_receives_and_replies_to_agent_deliver() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from("/tmp").join(format!("li-{}-{short_id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("agent-pane42.sock");
        let mut inbox = AgentInbox::bind(sock_path.clone()).unwrap();

        let client = tokio::spawn(async move {
            let mut stream = UnixStream::connect(&sock_path).await.unwrap();
            let req = json!({
                "id": "req-1",
                "method": "agent.deliver",
                "params": {
                    "from": {
                        "host": "local",
                        "pane_id": "parent123",
                        "cwd": "/srv/repo-a",
                        "title": "Coordinator"
                    },
                    "body": "Run cargo test",
                    "mode": "auto"
                }
            });
            stream
                .write_all(format!("{req}\n").as_bytes())
                .await
                .unwrap();
            stream.flush().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            serde_json::from_str::<Value>(line.trim()).unwrap()
        });

        let Some(InboxRequest::Deliver(incoming)) = inbox.recv().await else {
            panic!("expected agent.deliver request");
        };
        assert_eq!(incoming.request.body, "Run cargo test");
        assert_eq!(incoming.request.mode, DeliveryMode::Auto);
        assert_eq!(incoming.request.from.pane_id.as_deref(), Some("parent123"));
        incoming
            .reply_tx
            .send(Ok(AgentDeliverResult {
                pane_id: "pane42".to_owned(),
                session_id: "sess-1".to_owned(),
                delivery: DeliveryOutcome::Started,
            }))
            .unwrap();

        let resp = client.await.unwrap();
        assert_eq!(resp["id"], "req-1");
        assert_eq!(resp["result"]["pane_id"], "pane42");
        assert_eq!(resp["result"]["session_id"], "sess-1");
        assert_eq!(resp["result"]["delivery"], "started");

        inbox.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
