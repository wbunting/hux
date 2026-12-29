//! Tern ⇄ hux ACP interop smoke test.
//!
//! Usage: `tern-acp-interop <hux binary> <stub_agent.py>`
//!
//! Plays Tern's side of a custom ACP agent chat (Settings › Agents › Custom
//! agents → `hux acp`) against a real hux binary that wraps an offline
//! stub agent. Every request is built from the ACP schema types Tern uses and
//! every answer, `session/update` and agent request is decoded with them.
//!
//! The schema crate decodes leniently: a malformed list entry is skipped and a
//! malformed optional field falls back to its default, so Tern would render a
//! reply with pieces silently missing rather than refuse it. Each decoded
//! value is therefore serialized again and compared with what hux sent:
//! a dropped entry or a replaced value is a failure, a field the schema does
//! not know is reported as a note (Tern ignores it).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use agent_client_protocol_schema::{ProtocolVersion, v1 as acp};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(20);

fn main() {
    let mut args = std::env::args_os().skip(1);
    let (Some(hux), Some(stub)) = (args.next(), args.next()) else {
        eprintln!("usage: tern-acp-interop <hux> <stub_agent.py>");
        std::process::exit(2);
    };
    let root = std::env::temp_dir().join(format!("tern-acp-interop-{}", std::process::id()));
    let mut report = Report::default();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(Path::new(&hux), Path::new(&stub), &root, &mut report);
    }));
    let _ = std::fs::remove_dir_all(&root);
    for note in &report.notes {
        println!("note: {note}");
    }
    for failure in &report.failures {
        println!("FAIL: {failure}");
    }
    if outcome.is_err() || !report.failures.is_empty() {
        println!("tern-acp-interop: FAILED ({} checks passed)", report.passed);
        std::process::exit(1);
    }
    println!("tern-acp-interop: ok ({} checks passed)", report.passed);
}

#[derive(Default)]
struct Report {
    passed: usize,
    failures: Vec<String>,
    notes: Vec<String>,
}

impl Report {
    fn check(&mut self, ok: bool, what: impl Into<String>) {
        if ok {
            self.passed += 1;
        } else {
            self.failures.push(what.into());
        }
    }
}

fn run(hux: &Path, stub: &Path, root: &Path, report: &mut Report) {
    let home = root.join("home");
    let project = root.join("project");
    let other = root.join("other");
    for dir in [&home, &project, &other] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let project = project.canonicalize().unwrap();
    let other = other.canonicalize().unwrap();
    let config = root.join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"[defaults]
provider = "stub"
approval = "ask"
store = {store:?}
[pi_compat]
enabled = false
[autotitle]
enabled = false
[providers.stub]
driver = "acp"
command = ["python3", {stub:?}]
description = "Offline stub agent"
[providers.stub2]
driver = "acp"
command = ["python3", {stub:?}]
env = {{ STUB_NAME = "two" }}
description = "Second offline stub agent"
"#,
            store = root.join("sessions.db").display().to_string(),
            stub = stub.display().to_string(),
        ),
    )
    .unwrap();

    // First chat: what `tern` does on a fresh custom agent chat.
    let sid = {
        let mut agent = Agent::spawn(hux, &config, &home, &project);
        let init: acp::InitializeResponse = agent.call(report, "initialize", &initialize());
        report.check(
            init.protocol_version == ProtocolVersion::V1,
            "initialize: protocol version 1",
        );
        let caps = &init.agent_capabilities;
        report.check(caps.load_session, "initialize: loadSession");
        report.check(
            caps.session_capabilities.list.is_some(),
            "initialize: session list capability",
        );
        report.check(
            caps.session_capabilities.close.is_some(),
            "initialize: session close capability",
        );

        // A session in another folder, so `session/list` scoping is observable.
        let elsewhere: acp::NewSessionResponse =
            agent.call(report, "session/new", &new_session(&other));
        agent.prompt(report, &elsewhere.session_id, "elsewhere", None);

        let new: acp::NewSessionResponse =
            agent.call(report, "session/new", &new_session(&project));
        let sid = new.session_id.clone();
        let options = new.config_options.clone().unwrap_or_default();
        report.check(!options.is_empty(), "session/new: configOptions present");

        let (updates, stop) = agent.prompt(report, &sid, "hello", None);
        report.check(stop == acp::StopReason::EndTurn, "prompt: end_turn");
        report.check(
            text_of(&updates, |u| {
                matches!(u, acp::SessionUpdate::AgentMessageChunk(_))
            })
            .contains("stub reply: hello"),
            "prompt: agent_message_chunk carries the reply",
        );
        report.check(
            updates
                .iter()
                .any(|u| matches!(u, acp::SessionUpdate::AgentThoughtChunk(_))),
            "prompt: agent_thought_chunk forwarded",
        );
        if !updates
            .iter()
            .any(|u| matches!(u, acp::SessionUpdate::Plan(_)))
        {
            report.notes.push(
                "the wrapped agent's `plan` update is not forwarded (no plan card in Tern)".into(),
            );
        }

        // Tern's MCP servers reach the wrapped agent (stdio only).
        let (updates, _) = agent.prompt(report, &sid, "STUB_MCP", None);
        let mcp = text_of(&updates, |u| {
            matches!(u, acp::SessionUpdate::AgentMessageChunk(_))
        });
        report.check(
            mcp.contains("mcp=[tern-stdio]"),
            format!("session/new: stdio mcpServers forwarded to the provider (got {mcp:?})"),
        );

        // An approval round trip: Tern answers `session/request_permission`.
        let (updates, stop) = agent.prompt(report, &sid, "STUB_PERMISSION please", Some("allow"));
        report.check(
            stop == acp::StopReason::EndTurn,
            "permission prompt: end_turn",
        );
        let mut titles = Vec::new();
        for update in &updates {
            match update {
                acp::SessionUpdate::ToolCall(call) => titles.push(call.title.clone()),
                acp::SessionUpdate::ToolCallUpdate(update) => {
                    if let Some(title) = &update.fields.title {
                        titles.push(title.clone());
                    }
                }
                _ => {}
            }
        }
        report.check(!titles.is_empty(), "permission prompt: tool call shown");
        report.check(
            titles.iter().all(|t| t == "Edit notes.txt"),
            format!("permission prompt: tool card keeps its title (saw {titles:?})"),
        );
        let kinds: Vec<_> = updates
            .iter()
            .filter_map(|u| match u {
                acp::SessionUpdate::ToolCall(call) => Some(call.kind),
                _ => None,
            })
            .collect();
        report.check(
            kinds.iter().all(|k| *k == acp::ToolKind::Edit),
            format!("permission prompt: tool kind is edit (saw {kinds:?})"),
        );
        report.check(
            updates.iter().any(|u| {
                matches!(u, acp::SessionUpdate::ToolCallUpdate(t)
                if t.fields.status == Some(acp::ToolCallStatus::Completed))
            }),
            "permission prompt: allowed tool completes",
        );

        // Settings Tern offers from the session's config options.
        for option in &options {
            let acp::SessionConfigKind::Select(select) = &option.kind else {
                continue;
            };
            let Some(value) = select_values(select).into_iter().next() else {
                continue;
            };
            let request = acp::SetSessionConfigOptionRequest::new(
                sid.clone(),
                option.id.clone(),
                acp::SessionConfigOptionValue::value_id(value),
            );
            if option.id.0.as_ref() == "provider" {
                // Every other provider is a real CLI; switch providers below.
                continue;
            }
            let _: acp::SetSessionConfigOptionResponse =
                agent.call(report, "session/set_config_option", &request);
        }

        // Tern's provider picker: hand the chat to the second stub.
        let request = acp::SetSessionConfigOptionRequest::new(
            sid.clone(),
            "provider",
            acp::SessionConfigOptionValue::value_id("stub2"),
        );
        let switched: acp::SetSessionConfigOptionResponse =
            agent.call(report, "session/set_config_option", &request);
        let current = switched.config_options.iter().find_map(|o| match &o.kind {
            acp::SessionConfigKind::Select(s) if o.id.0.as_ref() == "provider" => {
                Some(s.current_value.0.to_string())
            }
            _ => None,
        });
        report.check(
            current.as_deref() == Some("stub2"),
            format!("provider switch: picker shows stub2 (got {current:?})"),
        );
        let (updates, _) = agent.prompt(report, &sid, "STUB_MCP", None);
        let reply = text_of(&updates, |u| {
            matches!(u, acp::SessionUpdate::AgentMessageChunk(_))
        });
        report.check(
            reply.contains("two reply: mcp=[tern-stdio]"),
            format!(
                "provider switch: next turn runs on stub2 with the MCP servers (got {reply:?})"
            ),
        );

        // Stop: Tern sends `session/cancel` and expects the turn to end `cancelled`.
        let cancelled = agent.prompt_cancelled(report, &sid);
        report.check(
            cancelled == acp::StopReason::Cancelled,
            "cancel: stopReason cancelled",
        );

        // The sessions picker and `tern -c` scope `session/list` to the chat's folder.
        let here: acp::ListSessionsResponse = agent.call(
            report,
            "session/list",
            &acp::ListSessionsRequest::new().cwd(Some(project.clone())),
        );
        report.check(
            here.sessions.iter().any(|s| s.session_id == sid),
            "session/list(cwd): includes this folder's session",
        );
        report.check(
            here.sessions.iter().all(|s| s.cwd == project),
            format!(
                "session/list(cwd): only this folder's sessions (got {:?})",
                here.sessions
                    .iter()
                    .map(|s| s.cwd.clone())
                    .collect::<Vec<_>>()
            ),
        );
        let all: acp::ListSessionsResponse =
            agent.call(report, "session/list", &acp::ListSessionsRequest::new());
        report.check(
            all.sessions.len() >= 2,
            "session/list: unscoped lists every folder",
        );

        let _: acp::CloseSessionResponse = agent.call(
            report,
            "session/close",
            &acp::CloseSessionRequest::new(sid.clone()),
        );
        agent.close();
        sid
    };

    // Second chat: `tern -c` in the same folder reopens the newest session.
    let mut agent = Agent::spawn(hux, &config, &home, &project);
    let _: acp::InitializeResponse = agent.call(report, "initialize", &initialize());
    let list: acp::ListSessionsResponse = agent.call(
        report,
        "session/list",
        &acp::ListSessionsRequest::new().cwd(Some(project.clone())),
    );
    let newest = list
        .sessions
        .iter()
        .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
        .map(|s| s.session_id.clone());
    report.check(
        newest.as_ref() == Some(&sid),
        "continue: newest session here is the last chat",
    );
    let request = acp::LoadSessionRequest::new(sid.clone(), project.clone())
        .mcp_servers(mcp_servers())
        .additional_directories(vec![]);
    let (load, replay): (acp::LoadSessionResponse, _) =
        agent.call_collecting(report, "session/load", &request);
    report.check(
        load.config_options.is_some(),
        "session/load: configOptions present",
    );
    let user = text_of(&replay, |u| {
        matches!(u, acp::SessionUpdate::UserMessageChunk(_))
    });
    let reply = text_of(&replay, |u| {
        matches!(u, acp::SessionUpdate::AgentMessageChunk(_))
    });
    report.check(
        user.contains("hello") && user.contains("STUB_PERMISSION please"),
        format!("session/load: replays the user's messages (got {user:?})"),
    );
    report.check(
        reply.contains("stub reply: hello") && !reply.contains("native replay"),
        format!("session/load: replays the agent's replies once (got {reply:?})"),
    );
    let (after, _) = agent.prompt(report, &sid, "after load", None);
    let after_text = text_of(&after, |u| {
        matches!(u, acp::SessionUpdate::AgentMessageChunk(_))
    });
    report.check(
        after_text.contains("two reply: after load")
            && !after_text.contains("stub reply: hello")
            && !after_text.contains("native replay"),
        format!("prompt after load: only the new reply streams, on the switched provider (got {after_text:?})"),
    );
    agent.close();
}

fn initialize() -> acp::InitializeRequest {
    // As Tern's `client_caps(true)` (app/tern-acpchat/src/app/agent.rs).
    let mut meta = acp::Meta::new();
    meta.insert("terminal_output".to_owned(), Value::Bool(true));
    meta.insert("terminal-auth".to_owned(), Value::Bool(true));
    let caps = acp::ClientCapabilities::new()
        .fs(acp::FileSystemCapabilities::new()
            .read_text_file(true)
            .write_text_file(true))
        .terminal(true)
        .auth(acp::AuthCapabilities::new().terminal(true))
        .elicitation(
            acp::ElicitationCapabilities::new()
                .form(acp::ElicitationFormCapabilities::new())
                .url(acp::ElicitationUrlCapabilities::new()),
        )
        .session(
            acp::ClientSessionCapabilities::new()
                .config_options(
                    acp::SessionConfigOptionsCapabilities::new()
                        .boolean(acp::BooleanConfigOptionCapabilities::new()),
                )
                .notices(acp::NoticeCapabilities::new())
                .compaction(acp::CompactionCapabilities::new()),
        )
        .plan(acp::PlanCapabilities::new())
        .subagents(acp::SubagentCapabilities::new())
        .meta(meta);
    acp::InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(caps)
        .client_info(acp::Implementation::new("tern", "0.0.0-interop").title("Tern".to_owned()))
}

fn new_session(cwd: &Path) -> acp::NewSessionRequest {
    acp::NewSessionRequest::new(cwd.to_path_buf())
        .mcp_servers(mcp_servers())
        .additional_directories(vec![])
}

/// What Settings › Agents › MCP servers hands a session: a stdio server
/// (never started here: the stub only reports names) and an HTTP one.
fn mcp_servers() -> Vec<acp::McpServer> {
    vec![
        acp::McpServer::Stdio(
            acp::McpServerStdio::new("tern-stdio", "/bin/true")
                .args(vec!["--fake".into()])
                .env(vec![acp::EnvVariable::new("FAKE", "1")]),
        ),
        acp::McpServer::Http(acp::McpServerHttp::new(
            "tern-http",
            "http://127.0.0.1:9/mcp",
        )),
    ]
}

fn select_values(select: &acp::SessionConfigSelect) -> Vec<acp::SessionConfigValueId> {
    match &select.options {
        acp::SessionConfigSelectOptions::Ungrouped(options) => {
            options.iter().map(|o| o.value.clone()).collect()
        }
        acp::SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|g| g.options.iter().map(|o| o.value.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

fn text_of(updates: &[acp::SessionUpdate], pick: impl Fn(&acp::SessionUpdate) -> bool) -> String {
    updates
        .iter()
        .filter(|u| pick(u))
        .filter_map(|u| match u {
            acp::SessionUpdate::UserMessageChunk(c)
            | acp::SessionUpdate::AgentMessageChunk(c)
            | acp::SessionUpdate::AgentThoughtChunk(c) => match &c.content {
                acp::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

struct Agent {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    backlog: VecDeque<Value>,
    next_id: u64,
}

impl Agent {
    fn spawn(hux: &Path, config: &Path, home: &Path, cwd: &Path) -> Self {
        // Nothing of the caller's environment but PATH: no Keel pane, no
        // provider credentials, an empty HOME.
        let mut child = Command::new(hux)
            .args(["acp", "--config"])
            .arg(config)
            .arg("--cwd")
            .arg(cwd)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn hux acp");
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
            backlog: VecDeque::new(),
            next_id: 0,
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("agent stdin open");
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: &impl Serialize) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    fn next(&mut self, deadline: Instant) -> Value {
        if let Some(message) = self.backlog.pop_front() {
            return message;
        }
        let wait = deadline.saturating_duration_since(Instant::now());
        match self.lines.recv_timeout(wait) {
            Ok(line) => serde_json::from_str(&line)
                .unwrap_or_else(|err| panic!("hux wrote a non-JSON line ({err}): {line}")),
            Err(RecvTimeoutError::Timeout) => panic!("timed out waiting for hux"),
            Err(RecvTimeoutError::Disconnected) => panic!("hux closed its stdout"),
        }
    }

    fn call<T: DeserializeOwned + Serialize>(
        &mut self,
        report: &mut Report,
        method: &str,
        params: &impl Serialize,
    ) -> T {
        self.call_collecting(report, method, params).0
    }

    /// Sends a request and waits for its answer, decoding the `session/update`s
    /// that arrive meanwhile and answering permission requests with `allow`.
    fn call_collecting<T: DeserializeOwned + Serialize>(
        &mut self,
        report: &mut Report,
        method: &str,
        params: &impl Serialize,
    ) -> (T, Vec<acp::SessionUpdate>) {
        let id = self.request(method, params);
        let mut updates = Vec::new();
        let result = self.until_answer(report, id, method, &mut updates, Some("allow"));
        let result = result.unwrap_or_else(|err| panic!("{method} failed: {err}"));
        (decode(report, method, result), updates)
    }

    fn until_answer(
        &mut self,
        report: &mut Report,
        id: u64,
        what: &str,
        updates: &mut Vec<acp::SessionUpdate>,
        permit: Option<&str>,
    ) -> Result<Value, Value> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let message = self.next(deadline);
            let method = message.get("method").and_then(Value::as_str);
            match method {
                Some("session/update") => {
                    let note: acp::SessionNotification =
                        decode(report, "session/update", message["params"].clone());
                    updates.push(note.update);
                }
                Some("session/request_permission") => {
                    let request: acp::RequestPermissionRequest = decode(
                        report,
                        "session/request_permission",
                        message["params"].clone(),
                    );
                    let outcome = match permit {
                        Some(choice) => request
                            .options
                            .iter()
                            .find(|o| o.option_id.0.as_ref() == choice)
                            .map(|o| {
                                acp::RequestPermissionOutcome::Selected(
                                    acp::SelectedPermissionOutcome::new(o.option_id.clone()),
                                )
                            })
                            .unwrap_or(acp::RequestPermissionOutcome::Cancelled),
                        None => acp::RequestPermissionOutcome::Cancelled,
                    };
                    let answer = acp::RequestPermissionResponse::new(outcome);
                    self.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": answer }));
                }
                Some(other) => {
                    report
                        .notes
                        .push(format!("{what}: unhandled agent message {other}"));
                    if message.get("id").is_some() {
                        self.send(&json!({ "jsonrpc": "2.0", "id": message["id"],
                            "error": { "code": -32601, "message": "method not found" } }));
                    }
                }
                None if message.get("id") == Some(&json!(id)) => {
                    return match message.get("error") {
                        Some(err) => Err(err.clone()),
                        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                    };
                }
                None => report.notes.push(format!("{what}: stray answer {message}")),
            }
        }
    }

    fn prompt(
        &mut self,
        report: &mut Report,
        sid: &acp::SessionId,
        text: &str,
        permit: Option<&str>,
    ) -> (Vec<acp::SessionUpdate>, acp::StopReason) {
        let request = acp::PromptRequest::new(
            sid.clone(),
            vec![acp::ContentBlock::Text(acp::TextContent::new(text))],
        );
        let id = self.request("session/prompt", &request);
        let mut updates = Vec::new();
        let result = self
            .until_answer(
                report,
                id,
                "session/prompt",
                &mut updates,
                permit.or(Some("allow")),
            )
            .unwrap_or_else(|err| panic!("session/prompt failed: {err}"));
        let response: acp::PromptResponse = decode(report, "session/prompt", result);
        (updates, response.stop_reason)
    }

    /// Starts a turn the stub holds open, then sends Tern's Stop.
    fn prompt_cancelled(&mut self, report: &mut Report, sid: &acp::SessionId) -> acp::StopReason {
        let request = acp::PromptRequest::new(
            sid.clone(),
            vec![acp::ContentBlock::Text(acp::TextContent::new(
                "STUB_HANG until cancelled",
            ))],
        );
        let id = self.request("session/prompt", &request);
        // Wait for the turn to start streaming before stopping it.
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let message = self.next(deadline);
            if message.get("method").and_then(Value::as_str) == Some("session/update") {
                let _: acp::SessionNotification =
                    decode(report, "session/update", message["params"].clone());
                break;
            }
            self.backlog.push_back(message);
        }
        self.send(&json!({ "jsonrpc": "2.0", "method": "session/cancel",
            "params": acp::CancelNotification::new(sid.clone()) }));
        let result = self
            .until_answer(report, id, "cancelled prompt", &mut Vec::new(), None)
            .unwrap_or_else(|err| panic!("cancelled session/prompt failed: {err}"));
        let response: acp::PromptResponse = decode(report, "cancelled prompt", result);
        response.stop_reason
    }

    fn close(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        panic!("hux did not exit after stdin closed");
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Decodes `raw` as Tern would and reports anything the lenient decode lost.
fn decode<T: DeserializeOwned + Serialize>(report: &mut Report, what: &str, raw: Value) -> T {
    let typed: T = match serde_json::from_value(raw.clone()) {
        Ok(typed) => typed,
        Err(err) => {
            report
                .failures
                .push(format!("{what}: Tern cannot decode it ({err}): {raw}"));
            panic!("{what}: undecodable");
        }
    };
    let again = serde_json::to_value(&typed).unwrap();
    let mut lost = Vec::new();
    diff(&raw, &again, what, &mut lost, &mut report.notes);
    report.check(
        lost.is_empty(),
        format!("{what}: decoded without loss {lost:?}"),
    );
    typed
}

fn diff(raw: &Value, typed: &Value, path: &str, lost: &mut Vec<String>, notes: &mut Vec<String>) {
    match (raw, typed) {
        (Value::Object(raw), Value::Object(typed)) => {
            for (key, value) in raw {
                let here = format!("{path}.{key}");
                match typed.get(key) {
                    Some(t) => diff(value, t, &here, lost, notes),
                    None if value.is_null() => {}
                    None if key == "_meta" => {}
                    // Serialization skips the default status.
                    None if key == "status" && value == "pending" => {}
                    None => {
                        let note = format!("{} ignored by Tern's schema", generic(&here));
                        if !notes.contains(&note) {
                            notes.push(note);
                        }
                    }
                }
            }
        }
        (Value::Array(raw), Value::Array(typed)) => {
            if raw.len() == typed.len() {
                for (i, (r, t)) in raw.iter().zip(typed).enumerate() {
                    diff(r, t, &format!("{path}[{i}]"), lost, notes);
                }
            } else {
                lost.push(format!(
                    "{path}: {} of {} entries survive",
                    typed.len(),
                    raw.len()
                ));
            }
        }
        (Value::Number(r), Value::Number(t)) if r.as_f64() == t.as_f64() => {}
        (r, t) if r == t => {}
        (r, t) => lost.push(format!("{path}: sent {r}, Tern sees {t}")),
    }
}

/// `a.b[3].c` → `a.b[].c`, so one note covers every entry.
fn generic(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut skipping = false;
    for c in path.chars() {
        match c {
            '[' => {
                skipping = true;
                out.push_str("[]");
            }
            ']' => skipping = false,
            _ if skipping => {}
            _ => out.push(c),
        }
    }
    out
}
