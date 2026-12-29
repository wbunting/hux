//! What Tern (and other strict ACP clients) need from `hux acp` when it is
//! added as a custom agent, end to end through the real ACP driver wrapping
//! the offline `tern-interop/stub_agent.py`. The full schema-level check,
//! decoding with Tern's own ACP types, is `tests/tern-interop/run.sh`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hux_acp_server::{AcpServerOptions, serve_io};
use hux_core::{ApprovalMode, Config};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};

struct Client {
    w: DuplexStream,
    lines: Lines<BufReader<DuplexStream>>,
    next: u64,
}

impl Client {
    fn start(root: &Path) -> (Self, tokio::task::JoinHandle<hux_core::Result<()>>) {
        let stub = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tern-interop/stub_agent.py");
        let mut cfg = Config::default();
        cfg.pi_compat.enabled = false;
        cfg.autotitle.enabled = false;
        // The built-in `agy` entry is an ACP-driver provider; point it at the stub.
        cfg.providers.get_mut("agy").unwrap().command =
            vec!["python3".into(), "-u".into(), stub.display().to_string()];
        cfg.defaults.provider = "agy".into();
        let (w, sr) = tokio::io::duplex(1 << 20);
        let (sw, r) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(serve_io(
            sr,
            sw,
            cfg,
            Arc::new(hux_drivers::DefaultDriverFactory::default()),
            AcpServerOptions {
                pinned_provider: Some("agy".into()),
                default_model: None,
                approval: ApprovalMode::Ask,
                cwd: root.to_path_buf(),
                ephemeral: true,
            },
        ));
        (
            Self {
                w,
                lines: BufReader::new(r).lines(),
                next: 0,
            },
            server,
        )
    }

    async fn send(&mut self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.w.write_all(line.as_bytes()).await.unwrap();
    }

    /// Sends a request; returns its result and the `session/update`s before it,
    /// allowing any permission request.
    async fn call(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.next += 1;
        let id = self.next;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let mut updates = Vec::new();
        loop {
            let line =
                tokio::time::timeout(std::time::Duration::from_secs(20), self.lines.next_line())
                    .await
                    .expect("hux answers in time")
                    .unwrap()
                    .expect("hux output open");
            let msg: Value = serde_json::from_str(&line).unwrap();
            match msg.get("method").and_then(Value::as_str) {
                Some("session/update") => updates.push(msg["params"]["update"].clone()),
                Some("session/request_permission") => {
                    let option = msg["params"]["options"][0]["optionId"].clone();
                    self.send(&json!({"jsonrpc":"2.0","id":msg["id"],
                        "result":{"outcome":{"outcome":"selected","optionId":option}}}))
                        .await;
                }
                None if msg["id"] == json!(id) => {
                    assert!(msg.get("error").is_none(), "{method} failed: {msg}");
                    return (msg["result"].clone(), updates);
                }
                Some(_) | None => {}
            }
        }
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hux-tern-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn texts(updates: &[Value], tag: &str) -> String {
    updates
        .iter()
        .filter(|u| u["sessionUpdate"] == tag)
        .filter_map(|u| u["content"]["text"].as_str())
        .collect()
}

#[tokio::test]
async fn tern_custom_agent_chat_lists_reopens_and_keeps_tool_titles() {
    if std::process::Command::new("python3")
        .arg("-V")
        .output()
        .is_err()
    {
        eprintln!("skipping: python3 not found");
        return;
    }
    let root = scratch("root");
    let here = scratch("here");
    let there = scratch("there");
    let (mut c, server) = Client::start(&root);
    c.call(
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{}}),
    )
    .await;

    let (other, _) = c
        .call("session/new", json!({"cwd":there,"mcpServers":[]}))
        .await;
    // Tern's Settings › Agents › MCP servers: stdio ones reach the provider.
    let mcp = json!([
        {"name":"tern-stdio","command":"/bin/true","args":[],"env":[]},
        {"type":"http","name":"tern-http","url":"http://127.0.0.1:9/mcp","headers":[]}
    ]);
    let (new, _) = c
        .call("session/new", json!({"cwd":here,"mcpServers":mcp}))
        .await;
    let sid = new["sessionId"].as_str().unwrap().to_owned();
    c.call(
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":"hello"}]}),
    )
    .await;
    let (_, updates) = c
        .call(
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"STUB_MCP"}]}),
        )
        .await;
    // hux may add its own `keel` server inside a Keel pane.
    let names = texts(&updates, "agent_message_chunk");
    assert!(
        names.contains("tern-stdio") && !names.contains("tern-http"),
        "{names}"
    );

    // The first event for a call announces it; later ones never rename it to
    // the driver's placeholder.
    let (_, updates) = c
        .call(
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"STUB_PERMISSION please"}]}),
        )
        .await;
    let calls: Vec<&Value> = updates
        .iter()
        .filter(|u| u["toolCallId"] == "edit-1")
        .collect();
    assert_eq!(calls[0]["sessionUpdate"], "tool_call", "{updates:?}");
    assert_eq!(calls[0]["title"], "Edit notes.txt");
    assert_eq!(calls[0]["kind"], "edit");
    assert!(
        calls[1..]
            .iter()
            .all(|u| u["sessionUpdate"] == "tool_call_update"
                && u.get("title").is_none_or(|t| t == "Edit notes.txt")),
        "{updates:?}"
    );
    assert!(calls.iter().any(|u| u["status"] == "completed"));

    // `session/list` with `cwd` lists only that folder's sessions.
    let (list, _) = c.call("session/list", json!({"cwd":here})).await;
    let ids: Vec<&str> = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [sid.as_str()]);
    let (all, _) = c.call("session/list", json!({})).await;
    assert!(
        all["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["sessionId"] == other["sessionId"])
    );

    // `session/load` replays the conversation before answering.
    c.call("session/close", json!({"sessionId":sid})).await;
    let (_, replay) = c
        .call(
            "session/load",
            json!({"sessionId":sid,"cwd":here,"mcpServers":[]}),
        )
        .await;
    assert_eq!(
        texts(&replay, "user_message_chunk"),
        "helloSTUB_MCPSTUB_PERMISSION please"
    );
    let replayed = texts(&replay, "agent_message_chunk");
    assert!(
        replayed.contains("stub reply:") && !replayed.contains("native replay"),
        "{replayed}"
    );

    // A live session's load replays it too, and the next turn streams only itself.
    let (_, replay) = c
        .call(
            "session/load",
            json!({"sessionId":sid,"cwd":here,"mcpServers":[]}),
        )
        .await;
    assert_eq!(
        texts(&replay, "user_message_chunk"),
        "helloSTUB_MCPSTUB_PERMISSION please"
    );
    let (_, after) = c
        .call(
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"again"}]}),
        )
        .await;
    let answer = texts(&after, "agent_message_chunk");
    assert!(
        answer.contains("stub reply:") && answer.contains("again"),
        "{answer}"
    );
    assert!(!answer.contains("native replay"), "{answer}");

    drop(c);
    server.await.unwrap().unwrap();
    for dir in [root, here, there] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
