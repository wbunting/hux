//! Standards-compliant Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server.
//!
//! Exposes any `hux` provider (or a multi-provider router via ACP session modes
//! and config options) over stdio so T3 Code, Zed, `JetBrains`, Toad, or any other
//! ACP-compatible client can drive every wrapped CLI through one uniform target.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hux_core::driver::{McpServerSpec, PromptImage};
use hux_core::{
    ApprovalDecision, ApprovalMode, ApprovalOptionKind, ApprovalRequest, Config, DriverFactory,
    DriverSession, Result, RuntimeEvent, SessionStartOptions, SessionStore, StopReason,
    ToolCallStatus, UiDialogResponse,
};
use hux_drivers::{StartedSession, start_selected};
use hux_pi_compat::{ExpandedInput, PiCompatRegistry, PiExtensionBridge};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};

/// Configuration for running `hux acp`.
#[derive(Debug, Clone)]
pub struct AcpServerOptions {
    pub pinned_provider: Option<String>,
    pub default_model: Option<String>,
    pub approval: ApprovalMode,
    pub cwd: PathBuf,
    pub ephemeral: bool,
}

// The preparation lease also retains a candidate whose shutdown needs retrying.
#[derive(Default)]
struct Candidate {
    driver: Option<Arc<dyn DriverSession>>,
    bridge: Option<Arc<PiExtensionBridge>>,
}
impl Candidate {
    async fn stop(&mut self) -> Result<()> {
        if let Some(b) = self.bridge.take() {
            b.shutdown().await;
        }
        if let Some(driver) = &self.driver {
            driver.close().await?;
        }
        self.driver = None;
        Ok(())
    }
}
struct ColdLoad {
    stop: tokio::sync::watch::Sender<bool>,
    driver: Arc<Mutex<Candidate>>,
}
struct LiveAcpSession {
    closed: bool,
    // Invalidate reads staged before an outer setter, even when its response
    // is the only source of a new wrapped catalog (no driver notification).
    config_revision: u64,
    local_approval_revision: u64,
    config_writes: Arc<Mutex<()>>,
    candidate: Arc<Mutex<Candidate>>,
    stop_preparing: tokio::sync::watch::Sender<bool>,
    provider_name: String,
    cwd: PathBuf,
    // The client's stdio MCP servers, handed to every provider this session starts.
    mcp_servers: Vec<McpServerSpec>,
    approval: ApprovalMode,
    model: Option<String>,
    driver: Arc<dyn DriverSession>,
    events_rx: Arc<Mutex<mpsc::UnboundedReceiver<RuntimeEvent>>>,
    pending_handoff: Option<String>,
    turn_gate: Arc<Mutex<()>>,
    dispatch_gate: Arc<Mutex<()>>,
    cancel_preparation: tokio::sync::watch::Sender<u64>,
    // Only explicit Stop requests, scoped to this driver (not handoff/close).
    stop_requests: Arc<AtomicU64>,
    bridge: Option<Arc<PiExtensionBridge>>,
    config_watcher: Option<tokio::task::JoinHandle<()>>,
}

impl LiveAcpSession {
    async fn shutdown(&mut self) -> Result<()> {
        self.closed = true;
        self.cancel_preparation
            .send_modify(|n| *n = n.wrapping_add(1));
        self.stop_preparing.send_replace(true);
        // Ranked drivers publish child retirement while closing. Teardown is not
        // a catalog change: stop observing it before the driver drops its child.
        if let Some(task) = self.config_watcher.take() {
            task.abort();
        }
        if let Some(bridge) = self.bridge.take() {
            bridge.shutdown().await;
        }
        let active = self.driver.close().await;
        let candidate = self.candidate.lock().await.stop().await;
        active.and(candidate)
    }
    async fn sync_model(&mut self, sid: &str, store: &Mutex<SessionStore>) -> Result<()> {
        let current = self.driver.current_model();
        if self.model != current {
            store
                .lock()
                .await
                .set_session_model(sid, current.as_deref())?;
            self.model = current;
        }
        Ok(())
    }
}

impl Drop for LiveAcpSession {
    fn drop(&mut self) {
        if let Some(task) = self.config_watcher.take() {
            task.abort();
        }
    }
}

/// Run the ACP JSON-RPC 2.0 server reading from `stdin` and writing to `stdout`.
pub async fn serve_stdio(
    config: Config,
    factory: Arc<dyn DriverFactory>,
    opts: AcpServerOptions,
) -> Result<()> {
    serve_io(
        tokio::io::stdin(),
        tokio::io::stdout(),
        config,
        factory,
        opts,
    )
    .await
}

/// Run the ACP JSON-RPC 2.0 server over any async byte streams (stdio, duplex pipes, sockets).
pub async fn serve_io<R, W>(
    reader: R,
    mut writer: W,
    mut config: Config,
    factory: Arc<dyn DriverFactory>,
    opts: AcpServerOptions,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let store = if opts.ephemeral {
        // Drivers open `store_path()` themselves (ranked provider cooldowns).
        // An ephemeral server must neither read nor write the user's store:
        // every open of `:memory:` is a fresh, private database.
        config.defaults.store = Some(PathBuf::from(":memory:"));
        Arc::new(Mutex::new(SessionStore::open_in_memory()?))
    } else {
        Arc::new(Mutex::new(SessionStore::open(&config.store_path())?))
    };

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(mut line) = out_rx.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let pi_compat = PiCompatRegistry::load(&config.pi_compat, &opts.cwd);
    let state = Arc::new(ServerState {
        config,
        factory,
        store,
        opts,
        pi_compat,
        sessions: Mutex::new(HashMap::new()),
        disconnected: tokio::sync::watch::channel(false).0,
        cold_loads: Mutex::new(HashMap::new()),
        outbound_rpcs: Mutex::new(HashMap::new()),
        next_client_req_id: AtomicU64::new(1),
        out_tx,
    });

    let mut lines = BufReader::new(reader).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let has_method = msg.get("method").and_then(Value::as_str).is_some();
        let has_id = msg.get("id").is_some_and(|v| !v.is_null());

        if has_id && !has_method {
            // Client response to one of our server->client requests (e.g. session/request_permission)
            if let Some(id) = msg.get("id").and_then(Value::as_u64)
                && let Some(tx) = state.outbound_rpcs.lock().await.remove(&id)
            {
                let _ = tx.send(msg);
            }
            continue;
        }

        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let id = if has_id { msg.get("id").cloned() } else { None };
            let state_clone = Arc::clone(&state);
            let method_owned = method.to_owned();
            tokio::spawn(async move {
                state_clone.handle_message(id, &method_owned, params).await;
            });
        }
    }

    state.disconnected.send_replace(true);
    // Close all active provider sessions cleanly on EOF.
    {
        let sessions = std::mem::take(&mut *state.sessions.lock().await);
        for (sid, sess) in sessions {
            if let Err(err) = sess.lock().await.shutdown().await {
                tracing::warn!(%sid,%err,"provider shutdown failed on EOF");
            }
        }
    }
    drop(state);
    let _ = writer_task.await;
    Ok(())
}

struct ServerState {
    cold_loads: Mutex<HashMap<String, Arc<ColdLoad>>>,
    disconnected: tokio::sync::watch::Sender<bool>,
    config: Config,
    factory: Arc<dyn DriverFactory>,
    store: Arc<Mutex<SessionStore>>,
    opts: AcpServerOptions,
    pi_compat: PiCompatRegistry,
    sessions: Mutex<HashMap<String, Arc<Mutex<LiveAcpSession>>>>,
    outbound_rpcs: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    next_client_req_id: AtomicU64,
    out_tx: mpsc::UnboundedSender<String>,
}

impl ServerState {
    fn send_json(&self, val: &Value) {
        let _ = self.out_tx.send(val.to_string());
    }

    fn send_result(&self, id: &Value, result: &Value) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        }));
    }

    fn send_error(&self, id: &Value, code: i64, message: impl Into<String>) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into()
            }
        }));
    }

    fn send_session_update(&self, session_id: &str, update: &Value) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update
            }
        }));
    }

    async fn call_client(&self, method: &str, params: Value) -> Option<Value> {
        let id = self.next_client_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.outbound_rpcs.lock().await.insert(id, tx);
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        rx.await.ok()
    }

    fn watch_config(
        &self,
        sid: &str,
        session: &Arc<Mutex<LiveAcpSession>>,
        driver: &Arc<dyn DriverSession>,
        changes: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let mut changes = changes?;
        let session = Arc::downgrade(session);
        let config = self.config.clone();
        let sender = self.out_tx.clone();
        let store = self.store.clone();
        let sid = sid.to_owned();
        let driver = driver.clone();
        Some(tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                // Provider RPCs can stall. Never hold the live-session lock (or a
                // strong session reference) while discovering capabilities.
                let generation = *changes.borrow_and_update();
                let revision = {
                    let Some(live) = session.upgrade() else {
                        break;
                    };
                    let guard = live.lock().await;
                    if guard.closed || !Arc::ptr_eq(&guard.driver, &driver) {
                        break;
                    }
                    guard.config_revision
                };
                let options = match driver.live_config_options().await {
                    Ok(opts) => opts,
                    Err(err) => {
                        tracing::warn!(%sid,%err,"cannot publish wrapped configuration");
                        continue;
                    }
                };
                let models = driver.list_models().await.unwrap_or_default();
                let Some(live) = session.upgrade() else {
                    break;
                };
                let mut guard = live.lock().await;
                if !Arc::ptr_eq(&guard.driver, &driver) || guard.config_watcher.is_none() {
                    break;
                }
                if guard.closed || guard.config_revision != revision {
                    continue;
                }
                let db = store.lock().await;
                // Recheck after the last await; persist and publish one generation.
                if *changes.borrow() != generation {
                    continue;
                }
                let current = driver.current_model();
                if guard.model != current {
                    if let Err(err) = db.set_session_model(&sid, current.as_deref()) {
                        tracing::warn!(%sid,%err,"could not persist wrapped model update");
                        continue;
                    }
                    guard.model = current;
                }
                drop(db);
                let metadata = Self::build_session_metadata(
                    &config,
                    &sid,
                    &guard.provider_name,
                    guard.model.as_deref(),
                    guard.approval,
                    &models,
                    options,
                );
                let _ = sender.send(json!({ "jsonrpc": "2.0", "method": "session/update",
                    "params": { "sessionId": sid, "update": {
                        "sessionUpdate": "config_option_update", "configOptions": metadata["configOptions"]
                    }}
                }).to_string());
            }
        }))
    }

    async fn handle_message(&self, id: Option<Value>, method: &str, params: Value) {
        match method {
            "initialize" => {
                if let Some(id) = id {
                    let provider = self
                        .opts
                        .pinned_provider
                        .as_deref()
                        .unwrap_or(&self.config.defaults.provider);
                    let supports_images = self
                        .config
                        .provider(provider)
                        .is_ok_and(|cfg| cfg.driver == hux_core::DriverKind::PiRpc);
                    let proto = params
                        .get("protocolVersion")
                        .and_then(Value::as_u64)
                        .unwrap_or(1);
                    self.send_result(
                        &id,
                        &json!({
                            "protocolVersion": proto,
                            "agentInfo": {
                                "name": "hux",
                                "title": "hux Unified CLI Proxy",
                                "version": env!("CARGO_PKG_VERSION")
                            },
                            "agentCapabilities": {
                                "loadSession": true,
                                "promptCapabilities": {
                                    "image": supports_images,
                                    "audio": false,
                                    "embeddedContext": true
                                },
                                "sessionCapabilities": {
                                    "load": {},
                                    "list": {},
                                    "close": {}
                                }
                            },
                            "authMethods": []
                        }),
                    );
                }
            }
            "session/new" => {
                if let Some(id) = id {
                    self.handle_session_new(&id, &params).await;
                }
            }
            "session/load" => {
                if let Some(id) = id {
                    self.handle_session_load(&id, &params).await;
                }
            }
            "session/list" => {
                if let Some(id) = id {
                    // Clients scope the list to a folder (`cwd`) to continue
                    // its newest chat, and page through it with `cursor`.
                    let list = self
                        .store
                        .lock()
                        .await
                        .list_sessions(10_000)
                        .unwrap_or_default();
                    let cwd = params.get("cwd").and_then(Value::as_str);
                    let cursor = params.get("cursor").and_then(Value::as_str);
                    self.send_result(&id, &list_page(list, cwd, cursor, 50));
                }
            }
            "session/close" => {
                if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                    let pending = { self.cold_loads.lock().await.get(sid).cloned() };
                    if let Some(load) = &pending {
                        load.stop.send_replace(true);
                        if let Err(err) = load.driver.lock().await.stop().await {
                            if let Some(id) = id {
                                self.send_error(&id, -32000, err.to_string());
                            }
                            return;
                        }
                    }
                    let live = { self.sessions.lock().await.get(sid).cloned() };
                    if let Some(live) = live {
                        if let Err(err) = live.lock().await.shutdown().await {
                            if let Some(id) = id {
                                self.send_error(&id, -32000, err.to_string());
                            }
                            return;
                        }
                        let mut sessions = self.sessions.lock().await;
                        if sessions
                            .get(sid)
                            .is_some_and(|current| Arc::ptr_eq(current, &live))
                        {
                            sessions.remove(sid);
                        }
                    }
                    if let Some(load) = pending {
                        self.release_load(sid, &load).await;
                    }
                }
                if let Some(id) = id {
                    self.send_result(&id, &json!({}));
                }
            }
            "session/set_mode" => {
                if let Some(id) = id {
                    self.handle_set_provider_or_mode(&id, &params).await;
                }
            }
            "session/set_config_option" => {
                if let Some(id) = id {
                    self.handle_set_config_option(&id, &params).await;
                }
            }
            "session/prompt" => {
                if let Some(id) = id {
                    self.handle_session_prompt(&id, &params).await;
                }
            }
            "session/cancel" => {
                let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
                    return;
                };
                let session = { self.sessions.lock().await.get(sid).cloned() };
                if let Some(sess) = session {
                    let driver = {
                        let live = sess.lock().await;
                        live.stop_requests.fetch_add(1, Ordering::SeqCst);
                        live.cancel_preparation
                            .send_modify(|n| *n = n.wrapping_add(1));
                        live.driver.clone()
                    };
                    let _ = driver.interrupt().await;
                }
            }
            other => {
                if let Some(id) = id {
                    self.send_error(&id, -32601, format!("method not found: {other}"));
                }
            }
        }
    }

    // Before publication the registry cannot close this driver. Race both startup
    // and catalog discovery against EOF; once started, explicitly reap on failure.
    async fn prepare_initial(
        &self,
        opts: SessionStartOptions,
        stop: Option<&tokio::sync::watch::Sender<bool>>,
        candidate: &mut Candidate,
    ) -> Result<(
        StartedSession,
        Option<tokio::sync::watch::Receiver<u64>>,
        Vec<Value>,
        Vec<hux_core::ModelInfo>,
    )> {
        let mut signal = self.disconnected.subscribe();
        let eof = async {
            tokio::select! { _=signal.wait_for(|closed|*closed)=>{}, _=async { if let Some(stop)=stop {let _=stop.subscribe().wait_for(|b|*b).await;} else {std::future::pending::<()>().await;} }=>{} }
        };
        tokio::pin!(eof);
        let disconnected = || hux_core::CoreError::Config("client disconnected".into());
        let started = tokio::select! { biased;
            _=&mut eof=>return Err(disconnected()),
            started=start_selected(&self.config,&self.factory,&self.pi_compat,opts)=>started?,
        };
        candidate.driver = Some(started.driver.clone());
        candidate.bridge = started.bridge.clone();
        let changes = started.driver.config_option_changes();
        let catalog = tokio::select! {biased;
            _=&mut eof=>Err(disconnected()),
            res=async { let options=started.driver.config_options().await?; Ok((options,started.driver.list_models().await.unwrap_or_default())) }=>res,
        };
        match catalog {
            Ok((options, models)) => Ok((started, changes, options, models)),
            Err(err) => {
                candidate.stop().await?;
                Err(err)
            }
        }
    }

    async fn handle_session_new(&self, id: &Value, params: &Value) {
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| self.opts.cwd.clone(), PathBuf::from);

        let requested_provider = params
            .pointer("/_meta/provider")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.opts.pinned_provider.clone())
            .unwrap_or_else(|| self.config.defaults.provider.clone());

        let requested_model = params
            .pointer("/_meta/model")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.opts.default_model.clone());

        let mcp_servers = client_mcp_servers(params);
        let mut opts = SessionStartOptions::new(
            requested_provider.clone(),
            cwd.clone(),
            self.opts.approval,
            requested_model.clone(),
            None,
        );
        opts.mcp_servers.clone_from(&mcp_servers);
        let (
            StartedSession {
                driver,
                events: events_rx,
                bridge,
                ..
            },
            changes,
            options,
            models,
        ) = match self
            .prepare_initial(opts, None, &mut Candidate::default())
            .await
        {
            Ok(prepared) => prepared,
            Err(err) => {
                self.send_error(id, -32000, err.to_string());
                return;
            }
        };
        let native_id = driver.native_session_id();
        let active_model = driver.current_model().or(requested_model);
        let record = match self.store.lock().await.create_session(
            "ACP session",
            &requested_provider,
            active_model.as_deref(),
            &cwd.to_string_lossy(),
            native_id.as_deref(),
        ) {
            Ok(r) => r,
            Err(err) => {
                if let Some(ref b) = bridge {
                    b.shutdown().await;
                }
                let _ = driver.close().await;
                self.send_error(id, -32000, err.to_string());
                return;
            }
        };

        let response = Self::build_session_metadata(
            &self.config,
            &record.id,
            &requested_provider,
            active_model.as_deref(),
            self.opts.approval,
            &models,
            options,
        );

        let live = Arc::new(Mutex::new(LiveAcpSession {
            closed: false,
            config_revision: 0,
            config_writes: Default::default(),
            candidate: Default::default(),
            stop_preparing: tokio::sync::watch::channel(false).0,
            local_approval_revision: 0,
            provider_name: requested_provider,
            cwd,
            mcp_servers,
            approval: self.opts.approval,
            model: active_model,
            driver,
            events_rx: Arc::new(Mutex::new(events_rx)),
            pending_handoff: None,
            stop_requests: Default::default(),
            cancel_preparation: tokio::sync::watch::channel(0).0,
            turn_gate: Default::default(),
            dispatch_gate: Default::default(),
            bridge,
            config_watcher: None,
        }));
        self.publish_session(id, record.id, live, &response, changes, false)
            .await;
    }

    async fn handle_session_load(&self, id: &Value, params: &Value) {
        let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
            self.send_error(id, -32602, "missing sessionId");
            return;
        };

        let mut loads = self.cold_loads.lock().await;
        let existing = { self.sessions.lock().await.get(sid).cloned() };
        if let Some(existing) = existing {
            drop(loads);
            loop {
                let (driver, revision) = {
                    let guard = existing.lock().await;
                    if guard.closed {
                        self.send_error(id, -32002, "session closed during load");
                        return;
                    }
                    (guard.driver.clone(), guard.config_revision)
                };
                let changes = driver.config_option_changes();
                let options = driver.live_config_options().await;
                let models = driver.list_models().await.unwrap_or_default();
                let guard = existing.lock().await;
                if guard.closed {
                    self.send_error(id, -32002, "session closed during load");
                    return;
                }
                if !Arc::ptr_eq(&guard.driver, &driver)
                    || guard.config_revision != revision
                    || changes.is_some_and(|rx| rx.has_changed().unwrap_or(false))
                {
                    continue;
                }
                match options {
                    Ok(options) => {
                        self.replay_history(sid).await;
                        self.send_result(
                            id,
                            &Self::build_session_metadata(
                                &self.config,
                                sid,
                                &guard.provider_name,
                                driver
                                    .current_model()
                                    .or_else(|| guard.model.clone())
                                    .as_deref(),
                                guard.approval,
                                &models,
                                options,
                            ),
                        );
                    }
                    Err(err) => self.send_error(id, -32000, err.to_string()),
                }
                return;
            }
        }

        if loads.contains_key(sid) {
            self.send_error(id, -32000, "session load already pending");
            return;
        }
        let load = Arc::new(ColdLoad {
            stop: tokio::sync::watch::channel(false).0,
            driver: Default::default(),
        });
        let mut lease = load.driver.clone().lock_owned().await;
        loads.insert(sid.to_owned(), load.clone());
        drop(loads);
        self.cold_load(id, params, sid, &load, &mut lease).await;
        if lease.driver.is_none() && !*load.stop.borrow() {
            self.release_load(sid, &load).await;
        }
    }

    async fn release_load(&self, sid: &str, load: &Arc<ColdLoad>) {
        let mut loads = self.cold_loads.lock().await;
        if loads.get(sid).is_some_and(|p| Arc::ptr_eq(p, load)) {
            loads.remove(sid);
        }
    }

    async fn cold_load(
        &self,
        id: &Value,
        params: &Value,
        sid: &str,
        load: &ColdLoad,
        lease: &mut Candidate,
    ) {
        let record = match self.store.lock().await.get_session(sid) {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                self.send_error(id, -32002, format!("session not found: {sid}"));
                return;
            }
            Err(err) => {
                self.send_error(id, -32000, err.to_string());
                return;
            }
        };

        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| PathBuf::from(&record.cwd), PathBuf::from);

        let mut opts = SessionStartOptions::new(
            record.provider.clone(),
            cwd.clone(),
            self.opts.approval,
            record.model.clone(),
            record.native_session_id.clone(),
        );
        let mcp_servers = client_mcp_servers(params);
        opts.mcp_servers.clone_from(&mcp_servers);
        if record.provider == "auto" {
            // Replayed by the ranked session only if its child can't resume natively.
            match self.store.lock().await.build_handoff_context(sid, 16_000) {
                Ok(context) => opts.resume_transcript = Some(context),
                Err(err) => {
                    self.send_error(id, -32000, err.to_string());
                    return;
                }
            }
        }
        let (
            StartedSession {
                driver,
                events: events_rx,
                bridge,
                ..
            },
            changes,
            options,
            models,
        ) = match self.prepare_initial(opts, Some(&load.stop), lease).await {
            Ok(prepared) => prepared,
            Err(err) => {
                self.send_error(id, -32000, err.to_string());
                return;
            }
        };
        let resumed_model = driver.current_model();
        // A resumed provider may no longer support the stored selection. Save what
        // it actually selected before acknowledging load, even for an idle session.
        if resumed_model.is_some()
            && resumed_model != record.model
            && let Err(err) = self
                .store
                .lock()
                .await
                .set_session_model(sid, resumed_model.as_deref())
        {
            let _ = lease.stop().await;
            self.send_error(id, -32000, err.to_string());
            return;
        }
        let active_model = resumed_model.or(record.model);
        let meta = Self::build_session_metadata(
            &self.config,
            &record.id,
            &record.provider,
            active_model.as_deref(),
            self.opts.approval,
            &models,
            options,
        );

        let live = Arc::new(Mutex::new(LiveAcpSession {
            closed: false,
            config_revision: 0,
            config_writes: Default::default(),
            candidate: Default::default(),
            stop_preparing: tokio::sync::watch::channel(false).0,
            local_approval_revision: 0,
            provider_name: record.provider,
            cwd,
            mcp_servers,
            approval: self.opts.approval,
            model: active_model,
            driver,
            events_rx: Arc::new(Mutex::new(without_load_replay(events_rx))),
            pending_handoff: None,
            stop_requests: Default::default(),
            cancel_preparation: tokio::sync::watch::channel(0).0,
            turn_gate: Default::default(),
            dispatch_gate: Default::default(),
            bridge,
            config_watcher: None,
        }));
        if *load.stop.borrow() {
            let _ = lease.stop().await;
            self.send_error(id, -32002, "session closed during load");
            return;
        }
        self.publish_session(id, record.id, live, &meta, changes, true)
            .await;
        *lease = Candidate::default();
    }

    /// ACP's `session/load` streams the whole conversation back before it
    /// answers; clients clear the chat and rebuild it from this replay.
    async fn replay_history(&self, sid: &str) {
        let messages = match self.store.lock().await.get_messages(sid) {
            Ok(messages) => messages,
            Err(err) => {
                tracing::warn!(%sid, %err, "cannot replay session history");
                return;
            }
        };
        for update in history_updates(&messages) {
            self.send_session_update(sid, &update);
        }
    }

    async fn publish_session(
        &self,
        id: &Value,
        sid: String,
        live: Arc<Mutex<LiveAcpSession>>,
        response: &Value,
        changes: Option<tokio::sync::watch::Receiver<u64>>,
        replay: bool,
    ) {
        // Before the registry lock: replay reads the store.
        if replay {
            self.replay_history(&sid).await;
        }
        let mut sessions = self.sessions.lock().await;
        let mut guard = live.lock().await;
        if *self.disconnected.borrow() {
            drop(sessions);
            if let Err(err) = guard.shutdown().await {
                tracing::warn!(%sid,%err,"unpublished session shutdown failed");
            }
            return;
        }
        sessions.insert(sid.clone(), live.clone());
        self.send_result(id, response);
        guard.config_watcher = self.watch_config(&sid, &live, &guard.driver, changes);
    }

    async fn handle_set_provider_or_mode(&self, id: &Value, params: &Value) {
        let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
            self.send_error(id, -32602, "missing sessionId");
            return;
        };
        let Some(mode_id) = params.get("modeId").and_then(Value::as_str) else {
            self.send_error(id, -32602, "missing modeId");
            return;
        };
        if let Err(msg) = self.switch_session_provider(sid, mode_id, |meta| {
            self.send_session_update(sid,&json!({"sessionUpdate":"current_mode_update","currentModeId":meta["modes"]["currentModeId"]}));
            self.send_session_update(sid,&json!({"sessionUpdate":"config_option_update","configOptions":meta["configOptions"]}));
            self.send_result(id, &json!({}));
        }).await { self.send_error(id,-32000,msg); }
    }

    async fn handle_set_config_option(&self, id: &Value, params: &Value) {
        let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
            self.send_error(id, -32602, "missing sessionId");
            return;
        };
        let Some(config_id) = params.get("configId").and_then(Value::as_str) else {
            self.send_error(id, -32602, "missing configId");
            return;
        };
        let Some(value) = params.get("value") else {
            self.send_error(id, -32602, "missing value");
            return;
        };
        if matches!(config_id, "provider" | "model" | "approval") && !value.is_string() {
            self.send_error(id, -32602, "expected string value");
            return;
        }
        let string_value = value.as_str().unwrap_or_default();

        let Some(sess_arc) = self.sessions.lock().await.get(sid).cloned() else {
            self.send_error(id, -32002, format!("session not found: {sid}"));
            return;
        };

        if config_id == "provider" {
            if let Err(msg) = self
                .switch_session_provider(sid, string_value, |meta| {
                    self.send_result(id, &json!({"configOptions":meta["configOptions"]}));
                })
                .await
            {
                self.send_error(id, -32000, msg);
            }
            return;
        }
        let approval = if config_id == "approval" {
            match string_value.parse::<ApprovalMode>() {
                Ok(mode) => Some(mode),
                Err(err) => {
                    self.send_error(id, -32602, err.to_string());
                    return;
                }
            }
        } else {
            None
        };
        let (driver, writes, revision, local_revision, mut native_write) = {
            let mut guard = sess_arc.lock().await;
            if guard.closed {
                self.send_error(id, -32002, "session closed");
                return;
            }
            if let Some(mode) = approval {
                if !guard.closed && guard.driver.set_local_approval(mode) {
                    guard.approval = mode;
                    guard.local_approval_revision = guard.local_approval_revision.wrapping_add(1);
                    guard.config_revision = guard.config_revision.wrapping_add(1);
                    let revision = guard.config_revision;
                    let driver = guard.driver.clone();
                    drop(guard);
                    if let Err(msg) = self
                        .publish_live_catalog(sid, &sess_arc, &driver, revision, |meta| {
                            self.send_result(id, &json!({"configOptions":meta["configOptions"]}))
                        })
                        .await
                    {
                        self.send_error(id, -32000, msg);
                    }
                    return;
                }
            }
            (
                guard.driver.clone(),
                guard.config_writes.clone(),
                guard.config_revision,
                guard.local_approval_revision,
                approval.map(|m| guard.driver.clone().prepare_approval_write(m)),
            )
        };
        let target = if matches!(config_id, "approval" | "model") {
            None
        } else {
            match driver.prepare_option_target(config_id).await {
                Ok(target) => target,
                Err(err) => {
                    self.send_error(id, -32602, err.to_string());
                    return;
                }
            }
        };
        let _write = writes.lock().await;
        {
            let guard = sess_arc.lock().await;
            if guard.closed
                || !Arc::ptr_eq(&guard.driver, &driver)
                || (target.is_some() && guard.config_revision != revision)
                || (approval.is_some() && guard.local_approval_revision != local_revision)
            {
                self.send_error(id, -32000, "session changed during option validation");
                return;
            }
        }
        let result = match config_id {
            "model" => driver.set_model(string_value).await,
            "approval" => native_write.take().expect("staged approval").await,
            other => driver.set_prepared_option(target, other, value).await,
        };
        if let Err(err) = result {
            self.send_error(
                id,
                if matches!(config_id, "model" | "approval") {
                    -32000
                } else {
                    -32602
                },
                err.to_string(),
            );
            return;
        }
        let revision = {
            let mut guard = sess_arc.lock().await;
            if guard.closed || !Arc::ptr_eq(&guard.driver, &driver) {
                self.send_error(id, -32000, "session changed during setter");
                return;
            }
            if let Some(mode) = approval {
                if guard.local_approval_revision != local_revision {
                    self.send_error(id, -32000, "approval write superseded");
                    return;
                }
                guard.approval = mode;
            }
            guard.config_revision = guard.config_revision.wrapping_add(1);
            if let Err(err) = guard.sync_model(sid, &self.store).await {
                self.send_error(id, -32000, err.to_string());
                return;
            }
            guard.config_revision
        };
        drop(_write); // Publication may block, but a newer policy must take effect immediately.
        if let Err(msg) = self
            .publish_live_catalog(sid, &sess_arc, &driver, revision, |meta| {
                self.send_result(id, &json!({"configOptions":meta["configOptions"]}))
            })
            .await
        {
            self.send_error(id, -32000, msg);
        }
    }

    async fn publish_live_catalog(
        &self,
        sid: &str,
        session: &Mutex<LiveAcpSession>,
        driver: &Arc<dyn DriverSession>,
        revision: u64,
        publish: impl FnOnce(&Value) + Send,
    ) -> std::result::Result<(), String> {
        loop {
            let changes = driver.config_option_changes();
            // A native approval restoration in config_options may change the model catalog.
            let options = driver.config_options().await.map_err(|e| e.to_string())?;
            let models = driver.list_models().await.unwrap_or_default();
            let mut guard = session.lock().await;
            if guard.closed
                || !Arc::ptr_eq(driver, &guard.driver)
                || revision != guard.config_revision
            {
                return Err("session changed during catalog discovery".into());
            }
            if changes.is_some_and(|rx| rx.has_changed().unwrap_or(false)) {
                continue;
            }
            guard
                .sync_model(sid, &self.store)
                .await
                .map_err(|e| e.to_string())?;
            publish(&Self::build_session_metadata(
                &self.config,
                sid,
                &guard.provider_name,
                guard.model.as_deref(),
                guard.approval,
                &models,
                options,
            ));
            return Ok(());
        }
    }

    async fn switch_session_provider(
        &self,
        sid: &str,
        target_provider: &str,
        publish: impl FnOnce(&Value) + Send,
    ) -> std::result::Result<(), String> {
        let resolved = self
            .config
            .parse_provider_target(target_provider)
            .map_err(|e| e.to_string())?;
        let requested_thinking = resolved.thinking_level().map_err(|e| e.to_string())?;

        let sess_arc = self
            .sessions
            .lock()
            .await
            .get(sid)
            .cloned()
            .ok_or_else(|| format!("session not found: {sid}"))?;

        let guard = sess_arc.lock().await;
        let writes = guard.config_writes.clone();
        let revision = guard.config_revision;
        if guard.closed {
            return Err("session closed".into());
        }
        let original = guard.driver.clone();
        let approval = guard.approval;
        let provider = resolved.provider.as_str();
        let snapshot = |driver: Arc<dyn DriverSession>, fallback: Option<String>| async move {
            let options = driver
                .config_options()
                .await
                .map_err(|err| err.to_string())?;
            let models = driver.list_models().await.unwrap_or_default();
            let model = driver.current_model().or(fallback);
            let meta = Self::build_session_metadata(
                &self.config,
                sid,
                provider,
                model.as_deref(),
                approval,
                &models,
                options,
            );
            Ok::<_, String>((model, meta))
        };
        if guard.provider_name == resolved.provider
            && resolved.model.is_none()
            && resolved.effort.is_none()
        {
            drop(guard);
            return self
                .publish_live_catalog(sid, &sess_arc, &original, revision, publish)
                .await;
        }
        let mut lease = guard
            .candidate
            .clone()
            .try_lock_owned()
            .map_err(|_| "provider switch already in progress".to_owned())?;
        let mut stop = guard.stop_preparing.subscribe();
        let cancelled = || "session closed during provider switch".to_owned();
        let cwd = guard.cwd.clone();
        let mcp_servers = guard.mcp_servers.clone();
        let dispatch_gate = guard.dispatch_gate.clone();
        drop(guard); // Starting/discovering an external provider must not block cancel.
        lease.stop().await.map_err(|e| e.to_string())?;

        let mut opts = SessionStartOptions::new(
            resolved.provider.clone(),
            cwd,
            approval,
            resolved.model.clone(),
            None,
        );
        opts.mcp_servers = mcp_servers;
        opts.thinking_level = requested_thinking;
        opts.require_model = resolved.model.is_some();
        let StartedSession {
            driver: new_driver,
            events: new_rx,
            bridge: new_bridge,
            ..
        } = tokio::select! { biased;
            _ = stop.changed() => return Err(cancelled()),
            started = start_selected(&self.config,&self.factory,&self.pi_compat,opts) => started.map_err(|e|e.to_string())?,
        };
        lease.driver = Some(new_driver.clone());
        lease.bridge = new_bridge.clone();
        let changes = new_driver.config_option_changes();
        let mut remove_stopped = false;
        let prepared = async {
            // Only preparation is cancellable. Once we own the live lock, finish
            // the handoff atomically with respect to close. Never wait for that
            // lock uncancellably: close may already own it and be draining us.
            let (model,meta,mut guard)=tokio::select! { biased;
                _=stop.changed()=>return Err(cancelled()),
                ready=async {
                    let (model,meta)=snapshot(new_driver.clone(),resolved.model.clone()).await?;
                    // Dispatch owns this gate until delivery has been recorded (or
                    // cancelled). Acquire it before the live mutex, never across startup.
                    let _delivery=dispatch_gate.try_lock().map_err(|_| "session busy: prompt delivery unresolved; retry provider switch".to_owned())?;
                    let _write=writes.try_lock().map_err(|_| "session busy: config write unresolved; retry provider switch".to_owned())?;
                    let sessions=self.sessions.lock().await;
                    if !sessions.get(sid).is_some_and(|current|Arc::ptr_eq(current,&sess_arc)){return Err(cancelled());}
                    Ok::<_,String>((model,meta,sess_arc.lock().await))
                }=>ready?,
            };
            if guard.closed
                || guard.config_revision != revision
                || !Arc::ptr_eq(&guard.driver, &original)
                || guard.approval != approval
            {
                return Err("session changed during provider switch".to_owned());
            }
            // We now hold the live mutex, so later dispatches cannot start on
            // the old provider. Snapshot before updating its durable identity.
            let handoff=self.store.lock().await.build_handoff_context(sid,16_000).map_err(|e|e.to_string())?;
            // Keep the validated candidate private until the original stops.
            original.close().await.map_err(|e| e.to_string())?;
            if let Some(task) = guard.config_watcher.take() {
                task.abort();
            }
            if let Some(b) = guard.bridge.take() {
                b.shutdown().await;
            }
            let persisted = self.store.lock().await.update_session_runtime(
                sid,
                &resolved.provider,
                model.as_deref(),
                new_driver.native_session_id().as_deref(),
            );
            if let Err(err) = persisted {
                // The durable row is unchanged, but its driver is stopped. Remove
                // only this instance so a subsequent load can reopen the record.
                guard.closed = true;
                remove_stopped=true;
                return Err(err.to_string());
            }
            Ok((guard, model, meta,handoff))
        }
        .await;
        let (mut guard, model, meta, handoff) = match prepared {
            Ok(tuple) => tuple,
            Err(err) => {
                lease
                    .stop()
                    .await
                    .map_err(|cleanup| format!("{err}; candidate shutdown failed: {cleanup}"))?;
                drop(lease);
                if remove_stopped {
                    let mut sessions = self.sessions.lock().await;
                    if sessions.get(sid).is_some_and(|s| Arc::ptr_eq(s, &sess_arc)) {
                        sessions.remove(sid);
                    }
                }
                return Err(err);
            }
        };
        lease.driver = None;
        lease.bridge = None;
        guard.bridge = new_bridge;
        guard.provider_name = resolved.provider;
        guard.model = model;
        guard.driver = new_driver;
        guard.events_rx = Arc::new(Mutex::new(new_rx));
        guard.pending_handoff = Some(handoff);
        guard
            .cancel_preparation
            .send_modify(|n| *n = n.wrapping_add(1));
        guard.turn_gate = Default::default();
        guard.dispatch_gate = Default::default();
        guard.stop_requests = Default::default();
        // Publish A before allowing the watcher to forward a newer buffered B.
        publish(&meta);
        guard.config_watcher = self.watch_config(sid, &sess_arc, &guard.driver, changes);
        Ok(())
    }

    async fn handle_session_prompt(&self, id: &Value, params: &Value) {
        let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
            self.send_error(id, -32602, "missing sessionId");
            return;
        };

        let (prompt_text, images) = match extract_prompt(params.get("prompt")) {
            Ok(prompt) => prompt,
            Err(message) => {
                self.send_error(id, -32602, message);
                return;
            }
        };
        if prompt_text.is_empty() && images.is_empty() {
            self.send_error(id, -32602, "empty prompt");
            return;
        }

        let Some(sess_arc) = self.sessions.lock().await.get(sid).cloned() else {
            self.send_error(id, -32002, format!("session not found: {sid}"));
            return;
        };

        let expanded_prompt = match self.pi_compat.expand_slash_input(&prompt_text) {
            Some(
                ExpandedInput::Skill { expanded, .. }
                | ExpandedInput::PromptTemplate { expanded, .. },
            ) => expanded,
            None => prompt_text.clone(),
        };

        let (turn_gate, dispatch_gate, mut cancel, registration, stop_requests, initial_stop) = {
            let live = sess_arc.lock().await;
            (
                live.turn_gate.clone(),
                live.dispatch_gate.clone(),
                live.cancel_preparation.subscribe(),
                live.driver.prompt_epoch(),
                live.stop_requests.clone(),
                live.stop_requests.load(Ordering::SeqCst),
            )
        };
        let stopped = || self.send_result(id, &json!({"stopReason":"cancelled"}));
        let _turn = tokio::select! {biased;_=cancel.changed()=>{stopped();return;},gate=turn_gate.lock()=>gate};
        let dispatch = tokio::select! {biased;_=cancel.changed()=>{stopped();return;},gate=dispatch_gate.lock()=>gate};
        let (driver, events_rx, provider_name, model, pending_handoff, bridge) = {
            let guard = sess_arc.lock().await;
            if !Arc::ptr_eq(&guard.turn_gate, &turn_gate)
                || !Arc::ptr_eq(&guard.dispatch_gate, &dispatch_gate)
            {
                self.send_error(id, -32000, "session changed before dispatch");
                return;
            }
            if guard.closed {
                self.send_error(id, -32002, "session is closing");
                return;
            }
            (
                Arc::clone(&guard.driver),
                Arc::clone(&guard.events_rx),
                guard.provider_name.clone(),
                guard.model.clone(),
                guard.pending_handoff.clone(),
                guard.bridge.clone(),
            )
        };

        let mut final_body = expanded_prompt;
        let mut bridge_ctx = None;
        if let Some(ref b) = bridge {
            let result = tokio::select! {biased;_=cancel.changed()=>{stopped();return;},res=b.before_prompt(&final_body)=>res};
            if let Ok(res) = result {
                final_body = res.prompt;
                bridge_ctx = res.injected_context;
            }
        }

        let mut sections = Vec::new();
        if let Some(handoff) = pending_handoff {
            sections.push(handoff);
        }
        if let Some(ctx) = bridge_ctx {
            sections.push(format!(
                "<pi_extension_context>\n{ctx}\n</pi_extension_context>"
            ));
        }
        sections.push(final_body);
        let effective_prompt = sections.join("\n\n");

        if cancel.has_changed().unwrap_or(true) {
            stopped();
            return;
        }
        let mut rx = events_rx.lock().await;
        let mut pre_events = std::collections::VecDeque::new();
        let dispatch_result = {
            let dispatch_fut =
                driver.dispatch_registered_with_images(&effective_prompt, &images, registration);
            tokio::pin!(dispatch_fut);
            let mut rx_open = true;
            loop {
                tokio::select! {
                    biased;
                    res = &mut dispatch_fut => break res,
                    maybe_evt = rx.recv(), if rx_open => match maybe_evt {
                        Some(RuntimeEvent::ApprovalRequested(req)) => {
                            let decision = self.forward_permission_to_client(sid, &req).await;
                            let _ = driver.respond_approval(&req.request_id, decision).await;
                        }
                        Some(RuntimeEvent::UiDialogRequested(dlg)) => {
                            let _ = driver
                                .respond_ui_dialog(&dlg.request_id, UiDialogResponse::Cancelled)
                                .await;
                        }
                        Some(evt) => pre_events.push_back(evt),
                        None => rx_open = false,
                    }
                }
            }
        };
        match dispatch_result {
            Ok(hux_core::driver::PromptDispatch::Sent) => {
                let mut guard = sess_arc.lock().await;
                if Arc::ptr_eq(&guard.driver, &driver) {
                    guard.pending_handoff = None;
                }
                let _ = self.store.lock().await.append_message(
                    sid,
                    "user",
                    &prompt_text,
                    &provider_name,
                    model.as_deref(),
                );
            }
            Ok(hux_core::driver::PromptDispatch::CancelledBeforeSend) => {
                self.send_result(id, &json!({"stopReason":"cancelled"}));
                return;
            }
            Err(err) => {
                self.send_error(id, -32000, err.to_string());
                return;
            }
        }
        drop(dispatch);

        let mut assistant_buf = String::new();
        let mut terminal = None;
        // Tool calls this turn has announced, with the title the client shows.
        let mut tool_titles: HashMap<String, String> = HashMap::new();
        let mut last_provider_error = None;

        while let Some(event) = match pre_events.pop_front() {
            Some(evt) => Some(evt),
            None => rx.recv().await,
        } {
            match event {
                RuntimeEvent::SessionStarted {
                    native_session_id,
                    ..
                } => {
                    // This event may have been queued before an idle catalog update or handoff.
                    let mut live = sess_arc.lock().await;
                    if Arc::ptr_eq(&live.driver, &driver) {
                        if let Some(native_id) = native_session_id.as_deref() {
                            let _ = self.store.lock().await.set_native_session_id(sid, Some(native_id));
                        }
                        if let Err(err) = live.sync_model(sid, &self.store).await {
                            tracing::warn!(%sid, %err, "could not persist current model");
                        }
                    }
                }
                RuntimeEvent::TextDelta { text } => {
                    assistant_buf.push_str(&text);
                    self.send_session_update(
                        sid,
                        &json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": text }
                        }),
                    );
                }
                RuntimeEvent::ThinkingDelta { text } => {
                    self.send_session_update(
                        sid,
                        &json!({
                            "sessionUpdate": "agent_thought_chunk",
                            "content": { "type": "text", "text": text }
                        }),
                    );
                }
                RuntimeEvent::ToolCall {
                    id: call_id,
                    title,
                    kind,
                    status,
                    input,
                    output,
                    images,
                } => {
                    let status_str = match status {
                        ToolCallStatus::Pending => "pending",
                        ToolCallStatus::InProgress => "in_progress",
                        ToolCallStatus::Completed => "completed",
                        ToolCallStatus::Failed => "failed",
                    };
                    let mut obj = tool_call_update(
                        &mut tool_titles,
                        call_id,
                        title,
                        kind.as_deref(),
                        status_str,
                    );
                    if let Some(map) = obj.as_object_mut() {
                        if let Some(inp) = input {
                            map.insert("rawInput".to_owned(), inp);
                        }
                        if let Some(out) = output {
                            map.insert("rawOutput".to_owned(), Value::String(out));
                        }
                        if !images.is_empty() {
                            let content: Vec<Value> = images
                                .into_iter()
                                .map(|img| {
                                    json!({
                                        "type": "content",
                                        "content": {
                                            "type": "image",
                                            "data": img.data,
                                            "mimeType": img.mime_type,
                                        }
                                    })
                                })
                                .collect();
                            map.insert("content".to_owned(), Value::Array(content));
                        }
                    }
                    self.send_session_update(sid, &obj);
                }
                RuntimeEvent::ApprovalRequested(req) => {
                    let decision = self.forward_permission_to_client(sid, &req).await;
                    let _ = driver.respond_approval(&req.request_id, decision).await;
                }
                RuntimeEvent::RateLimit(rl) => {
                    if !hux_core::herdr::is_blocking_rate_limit(&rl) {
                        continue;
                    }
                    let notice = format!(
                        "Rate limit ({}): {}",
                        rl.limit_type.as_deref().unwrap_or("quota"),
                        rl.status
                    );
                    self.send_session_update(
                        sid,
                        &json!({
                            "sessionUpdate": "agent_thought_chunk",
                            "content": { "type": "text", "text": format!("[hux] {notice}\n") }
                        }),
                    );
                }
                RuntimeEvent::Error { message, .. } => {
                    self.send_session_update(
                        sid,
                        &json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("\n[error] {message}\n") }
                        }),
                    );
                    last_provider_error = Some(message);
                }
                RuntimeEvent::TurnCompleted {
                    stop_reason: sr, ..
                } => {
                    terminal = Some(sr);
                    break;
                }
                RuntimeEvent::UiDialogRequested(dlg) => {
                    let _ = driver
                        .respond_ui_dialog(&dlg.request_id, UiDialogResponse::Cancelled)
                        .await;
                }
                RuntimeEvent::SessionTitle { title } => {
                    if self.config.autotitle.enabled && self.config.autotitle.from_harness
                        && let Some(clean) = hux_drivers::sanitize_title(&title, self.config.autotitle.effective_max_chars())
                        && self.store.lock().await.set_harness_title(sid, &clean).unwrap_or(false)
                    {
                        self.send_session_update(
                            sid,
                            &json!({
                                "sessionUpdate": "session_info_update",
                                "title": clean
                            }),
                        );
                    }
                }
                RuntimeEvent::Notice { message, .. } if provider_name == "auto" => self.send_session_update(sid,&json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":format!("[hux] {message}\n")}})),
                RuntimeEvent::Usage(_)
                | RuntimeEvent::Notice { .. }
                | RuntimeEvent::UiStatus { .. }
                | RuntimeEvent::UiWidget { .. }
                | RuntimeEvent::UiTitle { .. }
                | RuntimeEvent::SetEditorText { .. }
                | RuntimeEvent::BackgroundTurnStarted
                | RuntimeEvent::BackgroundTurnCompleted { .. }
                | RuntimeEvent::ProviderExtension { .. } => {}
            }
        }

        let model = driver.current_model().or(model);
        if !assistant_buf.is_empty() {
            let _ = self.store.lock().await.append_message(
                sid,
                "assistant",
                &assistant_buf,
                &provider_name,
                model.as_deref(),
            );
        }

        let stop_reason = terminal.unwrap_or(StopReason::TransportLost);
        let stop_str = match stop_reason {
            StopReason::TransportLost if stop_requests.load(Ordering::SeqCst) != initial_stop => {
                "cancelled"
            }
            StopReason::TransportLost => {
                self.send_error(
                    id,
                    -32000,
                    "provider event stream closed before turn completion",
                );
                return;
            }
            // ACP has no error stop reason. Return a JSON-RPC error so clients
            // don't record a rejected provider request as a successful turn.
            StopReason::Error => {
                self.send_error(
                    id,
                    -32000,
                    last_provider_error.unwrap_or_else(|| format!("{provider_name} turn failed")),
                );
                return;
            }
            StopReason::Cancelled => "cancelled",
            StopReason::MaxTokens => "max_tokens",
            StopReason::Refusal => "refusal",
            StopReason::EndTurn => "end_turn",
            StopReason::Other(ref s) => s.as_str(),
        };
        self.send_result(id, &json!({ "stopReason": stop_str }));
    }

    async fn forward_permission_to_client(
        &self,
        session_id: &str,
        req: &ApprovalRequest,
    ) -> ApprovalDecision {
        let options_json: Vec<Value> = req
            .options
            .iter()
            .map(|o| {
                let kind = match o.kind {
                    ApprovalOptionKind::AllowOnce => "allow_once",
                    ApprovalOptionKind::AllowAlways => "allow_always",
                    ApprovalOptionKind::RejectOnce => "reject_once",
                    ApprovalOptionKind::RejectAlways => "reject_always",
                };
                json!({
                    "optionId": o.id,
                    "name": o.label,
                    "kind": kind
                })
            })
            .collect();

        let params = json!({
            "sessionId": session_id,
            "toolCall": {
                "toolCallId": req.request_id,
                "title": req.title,
                "kind": normalize_acp_tool_kind(req.tool_name.as_deref()),
                "status": "pending",
                "rawInput": req.raw_input.clone().unwrap_or(Value::Null)
            },
            "options": options_json
        });

        let Some(resp) = self.call_client("session/request_permission", params).await else {
            return ApprovalDecision::Cancel;
        };

        let outcome = resp.pointer("/result/outcome");
        match outcome
            .and_then(|o| o.get("outcome"))
            .and_then(Value::as_str)
        {
            Some("selected") => {
                let selected_id = outcome
                    .and_then(|o| o.get("optionId"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let matched_kind = selected_id
                    .as_deref()
                    .and_then(|sid| req.options.iter().find(|o| o.id == sid).map(|o| o.kind));
                match matched_kind {
                    Some(ApprovalOptionKind::AllowAlways) => ApprovalDecision::AllowSession {
                        option_id: selected_id,
                    },
                    Some(ApprovalOptionKind::RejectOnce | ApprovalOptionKind::RejectAlways) => {
                        ApprovalDecision::Deny {
                            option_id: selected_id,
                            reason: Some("denied by ACP client".to_owned()),
                        }
                    }
                    _ => ApprovalDecision::AllowOnce {
                        option_id: selected_id,
                    },
                }
            }
            _ => ApprovalDecision::Cancel,
        }
    }

    fn build_session_metadata(
        config: &Config,
        session_id: &str,
        current_provider: &str,
        current_model: Option<&str>,
        approval: ApprovalMode,
        models: &[hux_core::ModelInfo],
        wrapped_options: Vec<Value>,
    ) -> Value {
        let mut available_modes: Vec<Value> = config
            .providers
            .iter()
            .filter(|(_, p)| p.is_enabled())
            .map(|(name, p)| {
                json!({
                    "id": name,
                    "name": name,
                    "description": p.description.clone().unwrap_or_else(|| format!("{} driver", p.driver))
                })
            })
            .collect();

        let mut provider_options: Vec<Value> = config
            .providers
            .iter()
            .filter(|(_, p)| p.is_enabled())
            .map(|(name, p)| {
                json!({
                    "value": name,
                    "name": name,
                    "description": p.description.clone().unwrap_or_else(|| p.driver.to_string())
                })
            })
            .collect();

        if !config.defaults.ranking.is_empty() {
            available_modes.push(json!({"id":"auto","name":"Auto (ranked)"}));
            provider_options.push(json!({"value":"auto","name":"Auto (ranked)"}));
        }
        let mut config_options = vec![
            json!({
                "id": "provider",
                "name": "Provider",
                "category": "mode",
                "type": "select",
                "currentValue": current_provider,
                "options": provider_options
            }),
            json!({
                "id": "approval",
                "name": "Approval Policy",
                "type": "select",
                "currentValue": approval.as_str(),
                "options": [
                    { "value": "ask", "name": "Ask before tools" },
                    { "value": "auto-edit", "name": "Auto-approve edits" },
                    { "value": "yolo", "name": "Auto-approve all" },
                    { "value": "plan", "name": "Read-only plan mode" }
                ]
            }),
        ];

        if !models.is_empty() {
            let model_opts: Vec<Value> = models
                .iter()
                .map(|m| json!({ "value": m.id, "name": m.name }))
                .collect();
            config_options.push(json!({
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": current_model.unwrap_or_default(),
                "options": model_opts
            }));
        }

        config_options.extend(wrapped_options.into_iter().filter(|option| {
            !matches!(
                option["id"].as_str(),
                Some("provider" | "model" | "approval")
            ) && option["category"] != "model"
        }));

        json!({
            "sessionId": session_id,
            "modes": {
                "currentModeId": current_provider,
                "availableModes": available_modes
            },
            "configOptions": config_options
        })
    }
}

const ACP_TOOL_KINDS: &[&str] = &[
    "read",
    "edit",
    "delete",
    "move",
    "search",
    "execute",
    "think",
    "fetch",
    "switch_mode",
    "other",
];

fn normalize_acp_tool_kind(tool_name: Option<&str>) -> &'static str {
    let Some(raw) = tool_name else {
        return "other";
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "read" | "read_file" | "view_file" | "view" | "imageview" => "read",
        "edit"
        | "write"
        | "edit_file"
        | "write_file"
        | "multiedit"
        | "notebookedit"
        | "filechange"
        | "item/filechange/requestapproval" => "edit",
        "delete" | "remove" => "delete",
        "move" | "rename" => "move",
        "search" | "grep" | "glob" | "find" | "ls" => "search",
        "execute"
        | "bash"
        | "shell"
        | "run_command"
        | "command"
        | "commandexecution"
        | "item/commandexecution/requestapproval" => "execute",
        "think" | "reasoning" => "think",
        "fetch" | "webfetch" | "websearch" | "web_search" | "web_fetch" => "fetch",
        "switch_mode" | "exitplanmode" => "switch_mode",
        _ => "other",
    }
}

/// A provider tool event as an ACP `tool_call` (first sighting) or
/// `tool_call_update` (a patch). Some drivers never send a `pending` event and
/// fill a missing title with a placeholder (`tool_call`, `tool` or the kind),
/// so the first event for an id announces the call, and an update only carries
/// a title that actually renames it. `kind` is mapped onto ACP's tool kinds;
/// a provider tool name that isn't one travels as `name`.
fn tool_call_update(
    announced: &mut HashMap<String, String>,
    call_id: String,
    title: String,
    raw_kind: Option<&str>,
    status: &str,
) -> Value {
    let placeholder = title.is_empty()
        || title == "tool_call"
        || title == "tool"
        || raw_kind.is_some_and(|k| k == title);
    let mut obj = serde_json::Map::new();
    match announced.get(&call_id) {
        None => {
            obj.insert("sessionUpdate".into(), "tool_call".into());
            obj.insert("title".into(), title.clone().into());
            obj.insert("kind".into(), normalize_acp_tool_kind(raw_kind).into());
            if announced.len() >= 1024 {
                announced.clear();
            }
            announced.insert(call_id.clone(), title);
        }
        Some(shown) => {
            obj.insert("sessionUpdate".into(), "tool_call_update".into());
            if !placeholder && *shown != title {
                obj.insert("title".into(), title.clone().into());
                announced.insert(call_id.clone(), title);
            }
            if raw_kind.is_some() {
                obj.insert("kind".into(), normalize_acp_tool_kind(raw_kind).into());
            }
        }
    }
    if let Some(raw) = raw_kind.map(str::trim)
        && !raw.is_empty()
        && !ACP_TOOL_KINDS.contains(&raw)
    {
        obj.insert("name".into(), raw.into());
    }
    obj.insert("toolCallId".into(), call_id.into());
    obj.insert("status".into(), status.into());
    Value::Object(obj)
}

/// A resumed provider can replay its own transcript while it loads (ACP agents
/// must). Those events are queued before the first turn and would otherwise
/// stream, and be stored, as that turn's reply; hux replays the stored
/// conversation itself. Everything else queued keeps its order.
fn without_load_replay(
    mut rx: mpsc::UnboundedReceiver<RuntimeEvent>,
) -> mpsc::UnboundedReceiver<RuntimeEvent> {
    let mut kept = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            RuntimeEvent::TextDelta { .. }
            | RuntimeEvent::ThinkingDelta { .. }
            | RuntimeEvent::ToolCall { .. } => {}
            other => kept.push(other),
        }
    }
    if kept.is_empty() {
        return rx;
    }
    let (tx, out) = mpsc::unbounded_channel();
    for event in kept {
        let _ = tx.send(event);
    }
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if tx.send(event).is_err() {
                break;
            }
        }
    });
    out
}

/// The stdio MCP servers a client's `session/new` or `session/load` hands the
/// agent (`mcpServers`), for the wrapped provider. Providers start stdio
/// servers only, so HTTP and SSE entries are skipped with a warning.
fn client_mcp_servers(params: &Value) -> Vec<McpServerSpec> {
    let Some(servers) = params.get("mcpServers").and_then(Value::as_array) else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|server| {
            let name = server.get("name").and_then(Value::as_str)?;
            let Some(command) = server
                .get("command")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
            else {
                tracing::warn!(name, "skipping a non-stdio MCP server from the client");
                return None;
            };
            let args = server
                .get("args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let env = server
                .get("env")
                .and_then(Value::as_array)
                .map(|vars| {
                    vars.iter()
                        .filter_map(|v| {
                            Some((
                                v.get("name")?.as_str()?.to_owned(),
                                v.get("value")?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(McpServerSpec {
                name: name.to_owned(),
                command: command.to_owned(),
                args,
                env,
            })
        })
        .collect()
}

/// Stored conversation as the `session/update`s `session/load` replays: the
/// user's prompts and the agent's text replies, in order.
fn history_updates(messages: &[hux_core::SessionMessage]) -> Vec<Value> {
    messages
        .iter()
        .filter(|m| m.kind == "text" && !m.content.is_empty())
        .filter_map(|m| {
            let tag = match m.role.as_str() {
                "user" => "user_message_chunk",
                "assistant" => "agent_message_chunk",
                _ => return None,
            };
            Some(json!({
                "sessionUpdate": tag,
                "content": { "type": "text", "text": m.content }
            }))
        })
        .collect()
}

/// One `session/list` page: sessions in `cwd` (every folder when `None`),
/// newest first, from the opaque offset `cursor`.
fn list_page(
    sessions: Vec<hux_core::SessionRecord>,
    cwd: Option<&str>,
    cursor: Option<&str>,
    page: usize,
) -> Value {
    let start = cursor.and_then(|c| c.parse::<usize>().ok()).unwrap_or(0);
    let matching: Vec<_> = sessions
        .into_iter()
        .filter(|s| cwd.is_none_or(|cwd| same_dir(&s.cwd, cwd)))
        .collect();
    let end = start.saturating_add(page).min(matching.len());
    let listed: Vec<Value> = matching
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .map(|s| {
            json!({
                "sessionId": s.id,
                "cwd": s.cwd,
                "title": s.title,
                "updatedAt": s.updated_at.to_rfc3339()
            })
        })
        .collect();
    let mut result = json!({ "sessions": listed });
    if end < matching.len() {
        result["nextCursor"] = Value::String(end.to_string());
    }
    result
}

fn same_dir(a: &str, b: &str) -> bool {
    let trim = |p: &str| -> String {
        let t = p.trim_end_matches('/');
        if t.is_empty() {
            p.to_owned()
        } else {
            t.to_owned()
        }
    };
    trim(a) == trim(b)
}

fn extract_prompt(
    prompt: Option<&Value>,
) -> std::result::Result<(String, Vec<PromptImage<'_>>), &'static str> {
    if let Some(s) = prompt.and_then(Value::as_str) {
        return Ok((s.to_owned(), Vec::new()));
    }
    let arr = prompt.and_then(Value::as_array).ok_or("invalid prompt")?;
    let mut parts = Vec::new();
    let mut images = Vec::new();
    for block in arr {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    parts.push(text.to_owned());
                }
            }
            Some("image") => {
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("missing image data")?;
                let mime_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .filter(|s| {
                        s.strip_prefix("image/")
                            .is_some_and(|sub| !sub.trim().is_empty())
                    })
                    .ok_or("invalid image mimeType")?;
                images.push(PromptImage { data, mime_type });
            }
            Some("resource") => {
                if let Some(text) = block.pointer("/resource/text").and_then(Value::as_str) {
                    let uri = block
                        .pointer("/resource/uri")
                        .and_then(Value::as_str)
                        .unwrap_or("resource");
                    parts.push(format!("[{uri}]\n{text}"));
                }
            }
            Some("resource_link") => {
                if let Some(uri) = block.get("uri").and_then(Value::as_str) {
                    parts.push(format!("[resource: {uri}]"));
                }
            }
            _ => {}
        }
    }
    Ok((parts.join("\n"), images))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_standard_acp_prompt_blocks() {
        let blocks = json!([
            { "type": "text", "text": "Hello" },
            { "type": "resource", "resource": { "uri": "file:///a.rs", "text": "fn main() {}" } }
        ]);
        let (extracted, images) = extract_prompt(Some(&blocks)).unwrap();
        assert!(images.is_empty());
        assert!(extracted.contains("Hello"));
        assert!(extracted.contains("file:///a.rs"));
        assert!(extracted.contains("fn main() {}"));
    }

    #[test]
    fn first_tool_event_announces_and_updates_keep_the_title() {
        let mut seen = HashMap::new();
        // Claude's first event is already in progress, named by its tool.
        let first = tool_call_update(
            &mut seen,
            "t1".into(),
            "Bash".into(),
            Some("Bash"),
            "in_progress",
        );
        assert_eq!(first["sessionUpdate"], "tool_call");
        assert_eq!(first["title"], "Bash");
        assert_eq!(first["kind"], "execute");
        assert_eq!(first["name"], "Bash");
        // Placeholder titles from drivers never rename the card.
        for placeholder in ["tool_call", "tool", "Bash", ""] {
            let update = tool_call_update(
                &mut seen,
                "t1".into(),
                placeholder.into(),
                Some("Bash"),
                "completed",
            );
            assert_eq!(update["sessionUpdate"], "tool_call_update");
            assert!(update.get("title").is_none(), "{update}");
        }
        let renamed = tool_call_update(&mut seen, "t1".into(), "ls -la".into(), None, "completed");
        assert_eq!(renamed["title"], "ls -la");
        assert!(renamed.get("kind").is_none());
        // ACP kinds pass through without a separate tool name.
        let acp = tool_call_update(
            &mut seen,
            "t2".into(),
            "Edit a.rs".into(),
            Some("edit"),
            "pending",
        );
        assert_eq!(acp["kind"], "edit");
        assert!(acp.get("name").is_none());
    }

    fn record(id: &str, cwd: &str) -> hux_core::SessionRecord {
        serde_json::from_value(json!({
            "id": id, "title": id, "provider": "pi", "model": null, "cwd": cwd,
            "native_session_id": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn session_list_scopes_to_cwd_and_pages() {
        let sessions: Vec<_> = (0..5)
            .map(|i| record(&format!("s{i}"), if i % 2 == 0 { "/a" } else { "/b/" }))
            .collect();
        let ids = |v: &Value| -> Vec<String> {
            v["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["sessionId"].as_str().unwrap().to_owned())
                .collect()
        };
        let here = list_page(sessions.clone(), Some("/a/"), None, 2);
        assert_eq!(ids(&here), ["s0", "s2"]);
        assert_eq!(here["nextCursor"], "2");
        let rest = list_page(sessions.clone(), Some("/a"), Some("2"), 2);
        assert_eq!(ids(&rest), ["s4"]);
        assert!(rest.get("nextCursor").is_none());
        assert_eq!(
            ids(&list_page(sessions.clone(), Some("/b"), None, 50)),
            ["s1", "s3"]
        );
        assert_eq!(ids(&list_page(sessions.clone(), None, None, 50)).len(), 5);
        assert_eq!(
            ids(&list_page(sessions, Some("/a"), Some("99"), 2)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn forwards_the_clients_stdio_mcp_servers() {
        let servers = client_mcp_servers(&json!({ "mcpServers": [
            { "name": "fs", "command": "/bin/mcp-fs", "args": ["--root", "/w"],
              "env": [{ "name": "TOKEN", "value": "x" }] },
            { "type": "http", "name": "linear", "url": "https://mcp.example/mcp", "headers": [] }
        ]}));
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "fs");
        assert_eq!(servers[0].command, "/bin/mcp-fs");
        assert_eq!(servers[0].args, ["--root", "/w"]);
        assert_eq!(servers[0].env.get("TOKEN").map(String::as_str), Some("x"));
        assert!(client_mcp_servers(&json!({})).is_empty());
    }

    #[test]
    fn normalizes_provider_tool_names_to_acp_tool_kinds() {
        assert_eq!(normalize_acp_tool_kind(Some("Bash")), "execute");
        assert_eq!(
            normalize_acp_tool_kind(Some("item/commandExecution/requestApproval")),
            "execute"
        );
        assert_eq!(
            normalize_acp_tool_kind(Some("item/fileChange/requestApproval")),
            "edit"
        );
        assert_eq!(normalize_acp_tool_kind(Some("Edit")), "edit");
        assert_eq!(normalize_acp_tool_kind(Some("Write")), "edit");
        assert_eq!(normalize_acp_tool_kind(Some("Read")), "read");
        assert_eq!(normalize_acp_tool_kind(Some("Grep")), "search");
        assert_eq!(normalize_acp_tool_kind(Some("think")), "think");
        assert_eq!(normalize_acp_tool_kind(Some("pi_confirm")), "other");
        assert_eq!(normalize_acp_tool_kind(None), "other");
    }
}
