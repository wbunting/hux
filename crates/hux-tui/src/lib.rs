//! Interactive Pi-fidelity Ratatui + Crossterm TUI for `hux`.

pub mod app;
pub mod chat;
pub mod chat_images;
pub mod chat_previews;
pub mod clipboard;
pub mod conversation;
pub mod editor;
pub mod fuzzy;
pub mod images;
pub mod journal;
pub mod markdown;
pub mod menu;
pub mod render;
pub mod selection;
pub mod theme;

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use hux_core::herdr::{
    format_approval_message, format_error_message, format_rate_limit_message,
    is_blocking_rate_limit, is_rate_limit_error_message,
};
use hux_core::{
    AgentDeliverRequest, AgentDeliverResult, AgentInbox, AgentMessageSender, ApprovalDecision,
    ApprovalMode, ApprovalOptionKind, AutotitleConfig, Config, CoreError, DeliveryMode,
    DeliveryOutcome, DriverCapabilities, DriverFactory, DriverKind, DriverSession,
    HerdrAgentState, HerdrReporter, ImageAttachment, InboxRequest, ModelInfo, Result,
    RuntimeEvent, SessionStartOptions, SessionStore, SlashCommandInfo, StopReason, ThinkingLevel,
    UiDialogKind, UiDialogResponse, UiWidgetPlacement, format_pane_message,
    format_provider_target_label, inbox_socket_path_for, parse_pane_message,
};
use hux_drivers::{
    StartedSession, check_providers_health, fallback_title_from_prompt, generate_title,
    is_trivial_greeting, sanitize_title, start_selected,
};
use hux_pi_compat::{
    BridgeAction, ExpandedInput, PiCompatRegistry, PiExtensionBridge, extension_tier_counts,
};
use ratatui::Terminal;
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use tokio::sync::{mpsc, oneshot};

use crate::app::{
    AppState, DialogOrigin, NoticeLevel, PendingUiDialog, QueuedAgentMessage, QueuedFollowUp,
    QueuedImagePrompt, ResourceSummary,
    SlashCommand, SubagentEntry, TranscriptItem, expand_at_files, parse_slash_command,
};
use crate::images::{
    CellMetrics, DEFAULT_IMAGE_WIDTH_CELLS, ImagePresenter, ImageProtocol, resolve_image_protocol,
};
use crate::menu::{
    AutocompleteState, AutocompleteTrigger, MenuItem, PickerKind, PickerState, SettingsSnapshot,
    all_model_items, format_token_count, handoff_items, session_items, settings_items, theme_items,
    thinking_items,
};
use crate::render::draw_ui;
use crate::selection::copy_to_clipboard;
use crate::theme::UiTheme;

/// Launch parameters for the interactive TUI.
#[derive(Debug, Clone)]
pub struct TuiLaunchOptions {
    pub provider: String,
    pub model: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    pub approval: ApprovalMode,
    pub cwd: PathBuf,
    pub resume_session_id: Option<String>,
    pub continue_latest: bool,
    pub initial_prompt: Option<String>,
    pub initial_images: Vec<PathBuf>,
    /// `cwd` was given explicitly (`--cwd`). Otherwise `--resume` reopens the session in the
    /// directory it last used (it may have moved with `set_directory`).
    pub cwd_explicit: bool,
    /// Start in conversation mode whatever the config says (`--conversation`).
    pub conversation: bool,
}

struct BashRunResult {
    command: String,
    output: String,
    exit_code: Option<i32>,
    excluded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TitleSource {
    #[default]
    None,
    Fallback,
    Autotitle,
    Refined,
    Harness,
    Manual,
}

#[derive(Default)]
struct TitleState {
    config: AutotitleConfig,
    generator: Option<(Config, Arc<dyn DriverFactory>)>,
    source: TitleSource,
    /// True when the first prompt was a brief greeting (e.g. "hello"), allowing
    /// the next substantive prompt to refine the thread title once.
    refinable: bool,
    replies: usize,
    /// If the opening request is still running, serialize the two passes.
    pending_refinement: Option<String>,
    native_write: Option<tokio::task::JoinHandle<()>>,
    /// Background small-model autotitle result: `(target_session_id, generated_title)`.
    rx: Option<oneshot::Receiver<(String, Option<String>)>>,
}

impl TitleState {
    fn new(config: Config, factory: Arc<dyn DriverFactory>) -> Self {
        let autotitle_cfg = config.autotitle.clone();
        Self {
            config: autotitle_cfg,
            generator: Some((config, factory)),
            ..Self::default()
        }
    }

    fn reset(&mut self, source: TitleSource) {
        self.source = source;
        self.refinable = false;
        self.replies = 0;
        self.pending_refinement = None;
        self.rx = None;
        self.cancel_native_write();
    }

    fn cancel_native_write(&mut self) {
        if let Some(task) = self.native_write.take() {
            task.abort();
        }
    }

    fn restore(&mut self, store: &SessionStore, state: &mut AppState) -> Result<()> {
        let (title, source) = store.session_title(&state.session_id)?;
        let source = match source.as_str() {
            "none" if title.is_empty() || title == "TUI session" => TitleSource::None,
            "auto" => TitleSource::Autotitle,
            "refined" => TitleSource::Refined,
            "harness" => TitleSource::Harness,
            _ => TitleSource::Manual,
        };
        self.reset(source);
        state.session_name = (source != TitleSource::None).then_some(title);
        if source == TitleSource::Autotitle {
            // A reply split around tool calls is stored as several rows.
            self.replies = store.replied_turns(&state.session_id, 2)?;
        }
        Ok(())
    }
}

/// Placeholder driver used when initial provider startup fails inside a managed
/// Keel/Herdr pane so the TUI stays open, surfaces the startup error, preserves
/// any initial prompt, and lets the user recover via `/model`, `/handoff`, or a prompt.
struct DisconnectedSession {
    provider_name: String,
    model: Option<String>,
    thinking_level: Option<ThinkingLevel>,
    detail: String,
}

#[async_trait::async_trait]
impl DriverSession for DisconnectedSession {
    fn provider_name(&self) -> &str {
        &self.provider_name
    }

    fn native_session_id(&self) -> Option<String> {
        None
    }

    fn current_model(&self) -> Option<String> {
        self.model.clone()
    }

    fn current_thinking_level(&self) -> Option<ThinkingLevel> {
        self.thinking_level
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities::default()
    }

    async fn send_prompt(&self, _prompt: &str) -> Result<()> {
        Err(CoreError::ProcessExited {
            provider: self.provider_name.clone(),
            detail: self.detail.clone(),
        })
    }

    async fn set_model(&self, _model: &str) -> Result<()> {
        Err(CoreError::ProcessExited {
            provider: self.provider_name.clone(),
            detail: self.detail.clone(),
        })
    }

    async fn interrupt(&self) -> Result<()> {
        Ok(())
    }

    async fn respond_approval(&self, _request_id: &str, _decision: ApprovalDecision) -> Result<()> {
        Err(CoreError::ProcessExited {
            provider: self.provider_name.clone(),
            detail: self.detail.clone(),
        })
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

struct ActiveRuntime {
    driver: Arc<dyn DriverSession>,
    events_rx: mpsc::UnboundedReceiver<RuntimeEvent>,
    models_rx: Option<oneshot::Receiver<(Option<String>, Vec<ModelInfo>)>>,
    thinking_levels_rx: Option<oneshot::Receiver<Vec<ThinkingLevel>>>,
    bash_rx: Option<oneshot::Receiver<BashRunResult>>,
    bash_abort_tx: Option<oneshot::Sender<()>>,
    prompt_rx: Option<oneshot::Receiver<Result<hux_core::driver::PromptDispatch>>>,
    pending_handoff: Option<String>,
    assistant_buf: String,
    herdr: HerdrReporter,
    inbox: Option<AgentInbox>,
    turn_blocked_by_error: bool,
    pi_compat: PiCompatRegistry,
    bridge: Option<Arc<PiExtensionBridge>>,
    bridge_rx: Option<mpsc::UnboundedReceiver<BridgeAction>>,
    provider_commands: Vec<SlashCommandInfo>,
    driver_kind: Option<DriverKind>,
    catalog: CatalogDiscovery,
    title: TitleState,
    journal: journal::TurnJournal,
}

/// Background model-catalog discovery for providers other than the active one,
/// so `/model` (`Ctrl+L`) can list every installed provider's models.
struct CatalogDiscovery {
    /// Providers whose catalog was requested (or delivered) during this process.
    requested: HashSet<String>,
    /// Providers with a discovery task still in flight.
    pending: HashSet<String>,
    /// Providers whose most recent discovery failed (shown in the subtitle).
    failed: std::collections::BTreeSet<String>,
    tx: mpsc::UnboundedSender<(String, std::result::Result<Vec<ModelInfo>, String>)>,
    rx: mpsc::UnboundedReceiver<(String, std::result::Result<Vec<ModelInfo>, String>)>,
}

impl Default for CatalogDiscovery {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            requested: HashSet::new(),
            pending: HashSet::new(),
            failed: std::collections::BTreeSet::new(),
            tx,
            rx,
        }
    }
}

fn resolve_concrete_provider(provider: &str, model: Option<&str>) -> Option<String> {
    if provider != "auto" {
        return (!provider.trim().is_empty()).then(|| provider.to_owned());
    }
    model
        .and_then(|m| m.split_once(':').map(|(p, _)| p))
        .filter(|p| !p.trim().is_empty() && *p != "auto")
        .map(str::to_owned)
}

/// Active `(concrete provider, model id)` with any `auto` child prefix stripped.
pub(crate) fn active_concrete_target(state: &AppState) -> (Option<String>, Option<String>) {
    let provider = resolve_concrete_provider(&state.provider, state.model.as_deref());
    let model = state.model.as_deref().map(|m| {
        if state.provider == "auto" {
            m.split_once(':').map_or(m, |(_, rest)| rest).to_owned()
        } else {
            m.to_owned()
        }
    });
    (provider, model)
}

/// Every known provider catalog, with the live driver's list for the active provider.
pub(crate) fn model_catalog(state: &AppState) -> BTreeMap<String, Vec<ModelInfo>> {
    let (provider, _) = active_concrete_target(state);
    let mut catalog = state.provider_models.clone();
    if let Some(p) = provider
        && !state.cached_models.is_empty()
    {
        catalog.insert(p, state.cached_models.clone());
    }
    for (provider, models) in &mut catalog {
        models.retain(|m| !hux_core::model_visibility::hidden(&state.hidden_models, provider, &m.id));
    }
    catalog
}

fn model_picker_items(state: &AppState) -> Vec<MenuItem> {
    let (provider, model) = active_concrete_target(state);
    let catalog = model_catalog(state);
    all_model_items(
        &state.cached_providers,
        &catalog,
        provider.as_deref(),
        model.as_deref(),
    )
}

fn model_picker_subtitle(pending: usize, failed: &std::collections::BTreeSet<String>) -> String {
    let mut out = "All providers \u{b7} other providers hand off with full context".to_owned();
    if pending > 0 {
        out = format!("{out} \u{b7} discovering {pending} provider(s)\u{2026}");
    }
    if !failed.is_empty() {
        let names: Vec<&str> = failed.iter().map(String::as_str).collect();
        out = format!("{out} \u{b7} unavailable: {}", names.join(", "));
    }
    out
}

/// Discover model catalogs of every installed provider (other than the active
/// one) in the background, once per refresh interval. Results arrive on
/// `runtime.catalog.rx` and are persisted via `cache_discovered_models`.
fn spawn_catalog_discovery(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    state: &AppState,
    runtime: &mut ActiveRuntime,
) {
    let (active, _) = active_concrete_target(state);
    for health in &state.cached_providers {
        let name = health.name.as_str();
        if name == "auto"
            || !health.installed
            || active.as_deref() == Some(name)
            || runtime.catalog.requested.contains(name)
        {
            continue;
        }
        runtime.catalog.requested.insert(name.to_owned());
        runtime.catalog.pending.insert(name.to_owned());
        runtime.catalog.failed.remove(name);
        let name = name.to_owned();
        let config = config.clone();
        let cwd = cwd.to_owned();
        let factory = Arc::clone(factory);
        let tx = runtime.catalog.tx.clone();
        tokio::spawn(async move {
            let result = hux_drivers::discover_models(
                &config,
                &factory,
                &name,
                &cwd,
                Duration::from_secs(45),
            )
            .await
            .map_err(|e| e.to_string());
            let _ = tx.send((name, result));
        });
    }
}

/// Split `<provider>:<model>` when `<provider>` is a configured hux provider.
fn split_provider_model<'a>(config: &Config, raw: &'a str) -> Option<(&'a str, &'a str)> {
    let (p, m) = raw.split_once(':')?;
    (p != "auto" && config.provider(p).is_ok() && !m.trim().is_empty()).then_some((p, m))
}

/// Keep live driver state intact. Only probe other CLIs after a picker requested them.
fn refresh_catalog(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    state: &AppState,
    runtime: &mut ActiveRuntime,
    manual: bool,
) {
    if !state.provider_exited && runtime.models_rx.is_none() {
        runtime.models_rx = Some(spawn_model_prefetch(Arc::clone(&runtime.driver)));
    }
    let catalog = &mut runtime.catalog;
    if manual || !catalog.requested.is_empty() || !catalog.failed.is_empty() {
        catalog.requested.clone_from(&catalog.pending);
        spawn_catalog_discovery(config, factory, cwd, state, runtime);
    }
}

fn apply_model_refresh(
    state: &mut AppState,
    store: &SessionStore,
    cwd: &Path,
    provider: Option<String>,
    models: Vec<ModelInfo>,
) {
    // A failed discovery or a late reply from the previous auto child must not
    // erase the last usable list or overwrite the current provider's catalog.
    if models.is_empty() || provider != active_concrete_target(state).0 {
        return;
    }
    state.models_loaded = true;
    if state.cached_models == models {
        return;
    }
    state.cached_models.clone_from(&models);
    cache_discovered_models(provider.as_deref(), &models, store, state);
    refresh_model_picker(state, None);
    state.sync_context_window_from_models();
    state.refresh_autocomplete(cwd, store);
}

fn spawn_model_prefetch(
    driver: Arc<dyn DriverSession>,
) -> oneshot::Receiver<(Option<String>, Vec<ModelInfo>)> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let models = tokio::time::timeout(Duration::from_secs(45), driver.list_models())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let concrete = resolve_concrete_provider(
            driver.provider_name(),
            driver.current_model().as_deref(),
        );
        let _ = tx.send((concrete, models));
    });
    rx
}

fn seed_handoff_caches(config: &Config, store: &SessionStore, state: &mut AppState) {
    state.ranked_providers.clone_from(&config.defaults.ranking);
    state.hidden_models.clone_from(&config.defaults.hidden_models);
    if let Ok(stored) = store.load_provider_models() {
        for (prov, models) in stored {
            let entry = state.provider_models.entry(prov).or_default();
            for m in models {
                if !entry.iter().any(|existing| existing.id == m.id) {
                    entry.push(m);
                }
            }
        }
    }
    for (name, cfg) in &config.providers {
        if !cfg.is_enabled() {
            continue;
        }
        if let Some(ref model_id) = cfg.model
            && !model_id.trim().is_empty()
        {
            let entry = state.provider_models.entry(name.clone()).or_default();
            if !entry.iter().any(|existing| existing.id == *model_id) {
                let nested_provider = model_id.split_once('/').map(|(p, _)| p.to_owned());
                entry.push(ModelInfo {
                    id: model_id.clone(),
                    name: model_id.clone(),
                    provider: nested_provider,
                    context_window: None,
                    supports_reasoning: None,
                });
            }
        }
    }
}

fn cache_discovered_models(
    concrete_provider: Option<&str>,
    models: &[ModelInfo],
    store: &SessionStore,
    state: &mut AppState,
) {
    let Some(prov) = concrete_provider else {
        return;
    };
    if prov == "auto" || models.is_empty() {
        return;
    }
    state
        .provider_models
        .insert(prov.to_owned(), models.to_vec());
    let _ = store.save_provider_models(prov, models);
    if let Some(picker) = state.picker.as_mut()
        && matches!(picker.kind, PickerKind::Handoff | PickerKind::Provider)
    {
        let selected_val = picker.selected_item().map(|f| f.item.value.clone());
        let updated = handoff_items(
            &state.cached_providers,
            &state.ranked_providers,
            &state.hidden_models,
            &state.provider_models,
            &state.provider,
            state.model.as_deref(),
            state.thinking_level,
        );
        picker.replace_items(updated, selected_val.as_deref());
    }
}

fn refresh_model_picker(
    state: &mut AppState,
    status: Option<(usize, &std::collections::BTreeSet<String>)>,
) {
    if !matches!(
        state.picker.as_ref().map(|p| p.kind),
        Some(PickerKind::Model)
    ) {
        return;
    }
    let updated = model_picker_items(state);
    if let Some(picker) = state.picker.as_mut() {
        let selected_val = picker.selected_item().map(|f| f.item.value.clone());
        picker.replace_items(updated, selected_val.as_deref());
        if let Some((pending, failed)) = status {
            picker.subtitle = Some(model_picker_subtitle(pending, failed));
        }
    }
}

fn spawn_thinking_prefetch(
    driver: Arc<dyn DriverSession>,
) -> oneshot::Receiver<Vec<ThinkingLevel>> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let levels = driver
            .available_thinking_levels()
            .await
            .unwrap_or_else(|_| ThinkingLevel::standard().to_vec());
        let _ = tx.send(levels);
    });
    rx
}

struct StartupPrefetch {
    commands_rx: Option<oneshot::Receiver<Vec<SlashCommandInfo>>>,
    health_rx: Option<oneshot::Receiver<Vec<hux_core::ProviderHealth>>>,
}

fn spawn_commands_prefetch(
    driver: Arc<dyn DriverSession>,
) -> oneshot::Receiver<Vec<SlashCommandInfo>> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let commands = driver.list_commands().await.unwrap_or_default();
        let _ = tx.send(commands);
    });
    rx
}

fn spawn_health_prefetch(config: Config) -> oneshot::Receiver<Vec<hux_core::ProviderHealth>> {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let health = check_providers_health(&config);
        let _ = tx.send(health);
    });
    rx
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) {
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal.show_cursor();
}

/// Populate `state.dynamic_commands` and `state.resources` from Pi compat registry, bridge, and provider commands.
fn sync_pi_resources(
    state: &mut AppState,
    pi_compat: &PiCompatRegistry,
    bridge: Option<&Arc<PiExtensionBridge>>,
    provider_commands: &[SlashCommandInfo],
) {
    let mut dyn_cmds: Vec<MenuItem> = Vec::new();

    for tpl in &pi_compat.prompts {
        dyn_cmds.push(MenuItem {
            value: tpl.name.clone(),
            label: tpl.name.clone(),
            badge: Some("[prompt]".to_owned()),
            description: Some(tpl.description.clone()),
            detail: None,
            is_active: false,
            extra_search: tpl.source.clone(),
            accepts_arg: true,
        });
    }

    for skill in &pi_compat.skills {
        let cmd_name = format!("skill:{}", skill.name);
        dyn_cmds.push(MenuItem {
            value: cmd_name.clone(),
            label: cmd_name,
            badge: Some("[skill]".to_owned()),
            description: Some(skill.description.clone()),
            detail: None,
            is_active: false,
            extra_search: format!("{} {}", skill.name, skill.source),
            accepts_arg: true,
        });
    }

    if let Some(b) = bridge {
        for c in &b.commands {
            dyn_cmds.push(MenuItem {
                value: c.name.clone(),
                label: c.name.clone(),
                badge: Some("[ext]".to_owned()),
                description: c.description.clone(),
                detail: None,
                is_active: false,
                extra_search: "extension".to_owned(),
                accepts_arg: true,
            });
        }
    }

    for c in provider_commands {
        if !dyn_cmds.iter().any(|existing| existing.value == c.name) {
            dyn_cmds.push(MenuItem {
                value: c.name.clone(),
                label: c.name.clone(),
                badge: Some(format!("[{}]", c.source)),
                description: c.description.clone(),
                detail: None,
                is_active: false,
                extra_search: c.source.clone(),
                accepts_arg: true,
            });
        }
    }

    state.dynamic_commands = dyn_cmds;

    let mut mcp_servers = Vec::new();
    if let Some(b) = bridge
        && !b.tools.is_empty()
    {
        mcp_servers.push(("hux-pi-bridge".to_owned(), b.tools.clone()));
    }

    state.resources = ResourceSummary {
        skill_names: pi_compat.skills.iter().map(|s| s.name.clone()).collect(),
        prompt_names: pi_compat.prompts.iter().map(|p| p.name.clone()).collect(),
        extension_names: pi_compat.extensions.iter().map(|e| e.name.clone()).collect(),
        mcp_servers,
        theme_entries: pi_compat
            .themes
            .iter()
            .map(|t| (t.name.clone(), t.source.clone()))
            .collect(),
    };
}

fn apply_theme_by_name(
    state: &mut AppState,
    pi_compat: &PiCompatRegistry,
    requested: &str,
) -> bool {
    if requested.eq_ignore_ascii_case("dark") || requested.eq_ignore_ascii_case("default") {
        "dark".clone_into(&mut state.theme_name);
        state.theme = UiTheme::dark();
        true
    } else if requested.eq_ignore_ascii_case("light") {
        "light".clone_into(&mut state.theme_name);
        state.theme = UiTheme::light();
        true
    } else if let Some(pi_theme) = pi_compat.resolve_theme(requested) {
        state.theme_name.clone_from(&pi_theme.name);
        state.theme = UiTheme::from_pi_theme(pi_theme);
        true
    } else {
        false
    }
}

/// Directory a `--resume` without `--cwd` should reopen in: the session's recorded cwd when
/// it differs from the launch directory and is still an accessible directory.
fn resumed_session_cwd(store: &SessionStore, opts: &TuiLaunchOptions) -> Option<PathBuf> {
    if opts.cwd_explicit {
        return None;
    }
    let rec = store
        .get_session(opts.resume_session_id.as_deref()?)
        .ok()??;
    let dir = hux_core::chat::resolve_directory(&rec.cwd).ok()?;
    (dir != opts.cwd).then_some(dir)
}

/// Run the interactive Pi-fidelity TUI until the user exits.
pub async fn run_tui(
    config: Config,
    factory: Arc<dyn DriverFactory>,
    mut opts: TuiLaunchOptions,
) -> Result<()> {
    let store = SessionStore::open(&config.store_path())?;
    if let Some(dir) = resumed_session_cwd(&store, &opts) {
        if !cfg!(test) {
            let _ = std::env::set_current_dir(&dir);
        }
        opts.cwd = dir;
    }

    // Resolve initial session (resume, continue, or create fresh)
    let (mut session_record, initial_provider, initial_model, resume_native_id, resumed_existing) =
        if let Some(ref sid) = opts.resume_session_id {
            let rec = store
                .get_session(sid)?
                .ok_or_else(|| hux_core::CoreError::SessionNotFound(sid.clone()))?;
            let p = rec.provider.clone();
            let m = opts.model.clone().or_else(|| rec.model.clone());
            let n = rec.native_session_id.clone();
            (rec, p, m, n, true)
        } else if opts.continue_latest {
            let cwd_str = opts.cwd.to_string_lossy().into_owned();
            if let Some(rec) = store.latest_session(Some(&cwd_str))? {
                let p = rec.provider.clone();
                let m = opts.model.clone().or_else(|| rec.model.clone());
                let n = rec.native_session_id.clone();
                (rec, p, m, n, true)
            } else {
                let rec = store.create_session(
                    "TUI session",
                    &opts.provider,
                    opts.model.as_deref(),
                    &cwd_str,
                    None,
                )?;
                (rec, opts.provider.clone(), opts.model.clone(), None, false)
            }
        } else {
            let cwd_str = opts.cwd.to_string_lossy().into_owned();
            let rec = store.create_session(
                "TUI session",
                &opts.provider,
                opts.model.as_deref(),
                &cwd_str,
                None,
            )?;
            (rec, opts.provider.clone(), opts.model.clone(), None, false)
        };

    let pi_compat = PiCompatRegistry::load(&config.pi_compat, &opts.cwd);
    let initial_thinking = opts.thinking_level.or_else(|| {
        pi_compat
            .ui_settings
            .default_thinking_level
            .as_deref()
            .and_then(|s| s.parse::<ThinkingLevel>().ok())
    });

    let mut start_opts = SessionStartOptions::new(
        initial_provider.clone(),
        opts.cwd.clone(),
        opts.approval,
        initial_model.clone(),
        resume_native_id,
    );
    start_opts.thinking_level = initial_thinking;
    if !resumed_existing && opts.initial_prompt.is_some() {
        start_opts.quiet_primary = true;
        start_opts.require_model = initial_provider != "auto" && initial_model.is_some();
    }
    start_opts.emit_unsolicited_events = true;
    // Like T3 Code, a resumed thread reattaches to its provider session. A ranked
    // session hands this transcript to its child only if that resume fails.
    if resumed_existing && initial_provider == "auto" {
        start_opts.resume_transcript =
            Some(store.build_handoff_context(&session_record.id, 16_000)?);
    }

    let mut state = AppState::with_cwd(
        opts.cwd.clone(),
        initial_provider.clone(),
        initial_model.clone(),
        opts.approval,
        session_record.id.clone(),
    );
    seed_handoff_caches(&config, &store, &mut state);
    if let Some(lvl) = initial_thinking {
        state.thinking_level = lvl;
    }

    // Apply user's Pi settings.json UI preferences (quietStartup, hideThinkingBlock, editorPaddingX, theme, etc.)
    if let Some(q) = pi_compat.ui_settings.quiet_startup {
        state.quiet_startup = q;
    }
    if let Some(h) = pi_compat.ui_settings.hide_thinking_block {
        state.hide_thinking = h;
    }
    if let Some(p) = pi_compat.ui_settings.editor_padding_x {
        state.editor_padding_x = p;
    }
    if let Some(max_items) = pi_compat.ui_settings.autocomplete_max_items {
        state.autocomplete_max_items = max_items;
    }
    state.zen_width = config.tui.zen_mode.then_some(config.tui.zen_width);
    state.show_images = config
        .tui
        .show_images
        .or(pi_compat.ui_settings.show_images)
        .unwrap_or(true);
    state.image_width_cells = config
        .tui
        .image_width_cells
        .or(pi_compat.ui_settings.image_width_cells)
        .unwrap_or(DEFAULT_IMAGE_WIDTH_CELLS)
        .clamp(10, 200);
    state.image_protocol = resolve_image_protocol(
        config.tui.image_protocol.as_deref(),
        pi_compat.ui_settings.image_protocol.as_deref(),
    );
    state.cell_metrics = CellMetrics::query_terminal();

    if config.pi_compat.themes {
        let _ = apply_theme_by_name(&mut state, &pi_compat, &config.tui.theme);
    }
    sync_pi_resources(&mut state, &pi_compat, None, &[]);

    // Preload prior messages when resuming a saved session, settling any
    // turn a dead process left running.
    let mut interrupted_on_resume = 0;
    match journal::restore_with_previews(&store, &session_record.id) {
        Ok(restored) => {
            state.items.extend_restored(restored.items, restored.images);
            interrupted_on_resume = restored.settled;
        }
        Err(err) => tracing::warn!(%err, "failed to restore transcript"),
    }

    let mut initial_title = TitleState::new(config.clone(), Arc::clone(&factory));
    initial_title.restore(&store, &mut state)?;

    // Enter terminal raw mode and paint an immediate frame BEFORE awaiting driver startup
    // so the user sees the themed TUI in <25ms instead of a blank pane for 0.5-1.6s.
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let _ = terminal.hide_cursor();
    let mut image_presenter = ImagePresenter::new(state.image_protocol);

    state.set_notice(format!("Starting {initial_provider}…"));
    let _ = terminal.draw(|frame| draw_ui(frame, &mut state));

    // Kick off provider health check (`which` across configured CLIs) in parallel with driver boot.
    let health_rx = Some(spawn_health_prefetch(config.clone()));
    let herdr = HerdrReporter::from_env();

    let mut startup_error: Option<String> = None;
    let StartedSession {
        driver,
        events: events_rx,
        bridge,
        bridge_events: bridge_rx,
        kind: driver_kind,
    } = match start_selected(&config, &factory, &pi_compat, start_opts).await {
        Ok(started) => started,
        Err(err) if herdr.config().is_some() => {
            let detail = err.to_string();
            startup_error = Some(detail.clone());
            let (_tx, rx) = mpsc::unbounded_channel();
            StartedSession {
                driver: Arc::new(DisconnectedSession {
                    provider_name: initial_provider.clone(),
                    model: initial_model.clone(),
                    thinking_level: initial_thinking,
                    detail,
                }),
                events: rx,
                bridge: None,
                bridge_events: None,
                kind: None,
            }
        }
        Err(err) => {
            restore_terminal(&mut terminal);
            return Err(err);
        }
    };
    state.clear_notice();
    if let Some(model) = driver.current_model().or(initial_model) {
        state.model = Some(model);
    }
    if let Some(lvl) = driver.current_thinking_level().or(initial_thinking) {
        state.thinking_level = lvl;
    }
    if startup_error.is_some() {
        state.provider_exited = true;
    }
    if config.conversation.enabled || opts.conversation {
        set_conversation(&config, &config.conversation.presenter, &mut state);
    }
    if bridge.is_some() {
        sync_pi_resources(&mut state, &pi_compat, bridge.as_ref(), &[]);
        if let Some(b) = bridge.as_ref().map(Arc::clone) {
            tokio::spawn(async move {
                b.notify_event("session_start", serde_json::json!({})).await;
            });
        }
    }

    let inbox = herdr.config().and_then(|cfg| {
        let sock_path = inbox_socket_path_for(&cfg.socket_path, &cfg.pane_id);
        match AgentInbox::bind(sock_path) {
            Ok(inbox) => Some(inbox),
            Err(err) => {
                tracing::debug!(%err, "failed to bind hux agent inbox socket");
                None
            }
        }
    });
    let start_source = if resumed_existing {
        "resume"
    } else {
        "startup"
    };
    if let Some(ref err_msg) = startup_error {
        let blocked_msg = format!("Failed to start {initial_provider}: {err_msg}");
        herdr.report_state(
            HerdrAgentState::Blocked,
            Some(&session_record.id),
            Some(&format_error_message(&blocked_msg)),
        );
    } else {
        herdr.report_state(HerdrAgentState::Idle, Some(&session_record.id), None);
    }
    if let Some(ref inbox_srv) = inbox {
        herdr.report_inbox(
            &session_record.id,
            inbox_srv.socket_path(),
            state.approval,
            Some(start_source),
        );
    } else {
        herdr.report_session(&session_record.id, Some(start_source));
    }
    herdr.report_metadata_with_approval(&state.provider, state.model.as_deref(), state.approval);
    herdr.report_title(state.session_name.as_deref());
    if let Some(ref title) = state.session_name {
        emit_terminal_title(title);
    }

    let models_rx = (!state.provider_exited).then(|| spawn_model_prefetch(Arc::clone(&driver)));
    let thinking_levels_rx =
        (!state.provider_exited).then(|| spawn_thinking_prefetch(Arc::clone(&driver)));
    let startup_prefetch = StartupPrefetch {
        commands_rx: (!state.provider_exited).then(|| spawn_commands_prefetch(Arc::clone(&driver))),
        health_rx,
    };
    let mut runtime = ActiveRuntime {
        catalog: CatalogDiscovery::default(),
        driver,
        events_rx,
        models_rx,
        thinking_levels_rx,
        bash_rx: None,
        bash_abort_tx: None,
        prompt_rx: None,
        pending_handoff: if interrupted_on_resume > 0 {
            Some(journal::interrupted_prompt_note())
        } else {
            None
        },
        assistant_buf: String::new(),
        herdr,
        inbox,
        turn_blocked_by_error: false,
        pi_compat,
        bridge,
        bridge_rx,
        provider_commands: Vec::new(),
        driver_kind,
        title: initial_title,
        journal: journal::TurnJournal::default(),
    };

    let initial_images = chat_images::compose_images(&opts.initial_images);
    if let Some(err_msg) = startup_error {
        if let Some(prompt) = opts.initial_prompt.filter(|s| !s.trim().is_empty()) {
            state.items.push_with_images(
                TranscriptItem::User { text: prompt.clone() },
                app::UserImages { images: initial_images, names: Vec::new() },
            );
            let _ = store.append_message(
                &session_record.id,
                "user",
                &prompt,
                &state.provider,
                state.model.as_deref(),
            );
            maybe_trigger_autotitle(
                &prompt,
                &opts.cwd,
                &store,
                &session_record.id,
                &mut state,
                &mut runtime,
            );
        }
        state.push_notice(
            format!("Failed to start {initial_provider}: {err_msg}"),
            NoticeLevel::Error,
        );
        state.push_notice(
            "Use /model or /handoff to switch, or send a prompt to retry.",
            NoticeLevel::Muted,
        );
    } else if let Some(prompt) = opts.initial_prompt.filter(|s| !s.trim().is_empty()) {
        submit_prompt_with_named_images(
            &prompt,
            &prompt,
            initial_images,
            Vec::new(),
            false,
            &config,
            &factory,
            &opts.cwd,
            &store,
            &session_record.id,
            &mut state,
            &mut runtime,
        )
        .await;
    }
    let run_result = tui_event_loop(
        &mut terminal,
        &config,
        &factory,
        &store,
        &mut opts.cwd,
        &mut session_record.id,
        &mut state,
        &mut runtime,
        &mut image_presenter,
        startup_prefetch,
    )
    .await;

    // Previews already built are kept; ones still being built are dropped.
    runtime.journal.previews.apply_ready(&store);
    // Quitting mid-turn stops the agent with it.
    runtime.journal.finish(
        &store,
        hux_core::TurnStatus::Interrupted,
        Some("hux_exit"),
    );

    if let Some(inbox) = runtime.inbox.take() {
        inbox.close();
    }
    let _ = image_presenter.clear_all(terminal.backend_mut());
    if let Some(ref b) = runtime.bridge {
        b.shutdown().await;
    }
    let _ = runtime.driver.close().await;
    runtime.herdr.release_and_shutdown().await;
    restore_terminal(&mut terminal);

    run_result
}

async fn recv_bridge_action(
    rx: &mut Option<mpsc::UnboundedReceiver<BridgeAction>>,
) -> Option<BridgeAction> {
    match rx {
        Some(ch) => ch.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_inbox_message(inbox: &mut Option<AgentInbox>) -> Option<InboxRequest> {
    match inbox {
        Some(srv) => srv.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
use journal::transcript_item_from_stored;

/// Draw one frame and bring inline image placements in line with it.
fn draw_frame(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut AppState,
    image_presenter: &mut ImagePresenter,
    last_area: &mut Option<Rect>,
) -> Result<()> {
    let started = Instant::now();
    let previous = *last_area;
    let area = terminal.draw(|frame| draw_ui(frame, state))?.area;
    // Ratatui's autoresize clears the screen (ED 2), which can discard
    // Ghostty's stored images. This can precede the Resize input event.
    if last_area
        .replace(area)
        .is_some_and(|previous| previous != area)
        && matches!(image_presenter.protocol(), ImageProtocol::Kitty { .. })
    {
        image_presenter.clear_all(terminal.backend_mut())?;
    }
    if state.frame_images_cells_dirty {
        image_presenter.mark_dirty();
    }
    if image_presenter.needs_iterm2_clear(&state.frame_images) {
        terminal.clear()?;
        terminal.draw(|frame| draw_ui(frame, state))?;
        image_presenter.mark_dirty();
    }
    let _ = image_presenter.sync_placements(
        terminal.backend_mut(),
        &state.frame_images,
        &mut state.image_cache,
    );
    if previous != Some(area) {
        tracing::debug!(target: "hux_resize", pid = std::process::id(), cols = area.width,
            rows = area.height, draw_us = started.elapsed().as_micros() as u64, "terminal drawn");
    }
    Ok(())
}

/// Turn conversation mode on, or change its presenter.
fn set_conversation(config: &Config, presenter: &str, state: &mut AppState) {
    match config.presenter_target(presenter) {
        Ok(target) => {
            if let Some(conversation) = state.conversation.as_deref_mut() {
                conversation.presenter = target;
                state.set_notice("Conversation presenter changed");
                return;
            }
            state.start_conversation(config.conversation.clone(), target);
            state.set_notice("Conversation mode (experimental) · /details shows the full record");
        }
        Err(err) => state.push_notice(format!("Conversation mode is off: {err}"), NoticeLevel::Error),
    }
}

/// Let the conversation catch up with the transcript and start the presenter calls it wants.
/// Returns whether the view changed. Does nothing when the mode is off.
fn drive_conversation(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    state: &mut AppState,
) -> bool {
    let changed = state.conversation_poll();
    let Some(conversation) = state.conversation.as_deref_mut() else {
        return false;
    };
    for ask in conversation.take_asks() {
        let (config, factory) = (config.clone(), Arc::clone(factory));
        let (target, tx) = (conversation.presenter.clone(), conversation.reply_sender());
        tokio::spawn(async move {
            let timeout = Duration::from_secs(config.conversation.timeout_secs.max(1));
            let started = Instant::now();
            let reply = hux_drivers::presenter::ask(
                &config, &factory, &target, &ask.brief, timeout, ask.cancel,
            )
            .await;
            tracing::debug!(target: conversation::LOG, kind = ?ask.brief.kind, ok = reply.is_ok(),
                ms = started.elapsed().as_millis() as u64, "presenter call");
            let _ = tx.send((ask.id, reply));
        });
    }
    changed
}

/// Periodic housekeeping. Returns whether anything visible changed, so an
/// idle session does not redraw (and re-lay out) on every tick.
fn on_tick(state: &mut AppState, runtime: &mut ActiveRuntime, store: &SessionStore) -> bool {
    let before = (
        state.items.generation(),
        state.transient_notice.is_some(),
        state.copied_badge_until.is_some(),
    );
    let animating = state.streaming || state.running_bash || state.presenting();
    if animating {
        state.spinner_tick = state.spinner_tick.wrapping_add(1);
    }
    state.expire_copied_badge(Instant::now());
    runtime.journal.maybe_flush(store);
    report_journal_error(state, runtime);
    if state
        .monitor_clear_at
        .is_some_and(|at| Instant::now() >= at)
    {
        flush_monitor_clear(state, &runtime.herdr);
    }
    if let Some(armed) = state.ctrl_c_armed_at
        && armed.elapsed() > Duration::from_millis(1800)
    {
        state.ctrl_c_armed_at = None;
        if state.transient_notice.as_deref() == Some("Press Ctrl+C again to exit") {
            state.clear_notice();
        }
    }
    let after = (
        state.items.generation(),
        state.transient_notice.is_some(),
        state.copied_badge_until.is_some(),
    );
    animating || before != after
}

#[allow(clippy::too_many_arguments)]
async fn tui_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &mut PathBuf,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
    image_presenter: &mut ImagePresenter,
    mut startup: StartupPrefetch,
) -> Result<()> {
    let mut term_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(120));
    let period = Duration::from_secs(5 * 60);
    let mut catalogs = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    catalogs.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Compare full terminal sizes, not the narrower centered Zen viewport.
    let mut last_area = None;
    // Every event except an idle tick may change what is on screen. A tick
    // redraws only when it advanced the spinner or changed visible state.
    let mut needs_draw = true;
    let mut chat = chat::ChatPublisher::new();
    loop {
        needs_draw |= drive_conversation(config, factory, state);
        publish_chat_revision(&mut chat, state, runtime);
        if std::mem::replace(&mut needs_draw, true) {
            draw_frame(terminal, state, image_presenter, &mut last_area)?;
        }

        tokio::select! {
            _ = tick.tick() => {
                needs_draw = on_tick(state, runtime, store);
            }
            reply = async {
                match state.conversation.as_deref_mut() {
                    Some(conversation) => conversation.next_reply().await,
                    None => std::future::pending().await,
                }
            } => {
                needs_draw = state.conversation_deliver(reply);
            }
            _ = catalogs.tick() => {
                refresh_catalog(config, factory, cwd, state, runtime, false);
            }
            models_res = async {
                match runtime.models_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.models_rx = None;
                if let Some((provider, models)) = models_res {
                    apply_model_refresh(state, store, cwd, provider, models);
                }
            }
            Some((provider, result)) = runtime.catalog.rx.recv() => {
                runtime.catalog.pending.remove(&provider);
                match result {
                    Ok(models) if !models.is_empty() => {
                        cache_discovered_models(Some(&provider), &models, store, state);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        // Allow the next `/model` open to retry this provider.
                        runtime.catalog.requested.remove(&provider);
                        runtime.catalog.failed.insert(provider.clone());
                        tracing::debug!(provider = %provider, error = %err, "model catalog discovery failed");
                    }
                }
                refresh_model_picker(
                    state,
                    Some((runtime.catalog.pending.len(), &runtime.catalog.failed)),
                );
            }
            thinking_res = async {
                match runtime.thinking_levels_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.thinking_levels_rx = None;
                if let Some(levels) = thinking_res
                    && !levels.is_empty()
                {
                    state.available_thinking_levels = levels;
                }
            }
            commands_res = async {
                match startup.commands_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                startup.commands_rx = None;
                if let Some(commands) = commands_res
                    && !commands.is_empty()
                {
                    runtime.provider_commands = commands;
                    sync_pi_resources(
                        state,
                        &runtime.pi_compat,
                        runtime.bridge.as_ref(),
                        &runtime.provider_commands,
                    );
                    state.refresh_autocomplete(cwd, store);
                }
            }
            health_res = async {
                match startup.health_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                startup.health_rx = None;
                if let Some(health) = health_res {
                    state.cached_providers = health;
                }
            }
            autotitle_res = async {
                match runtime.title.rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                finish_autotitle(autotitle_res, state, runtime, store, session_id);
            }
            Some(done) = runtime.journal.previews.rx.recv() => {
                // Saved for a later resume; the live view already shows these images.
                needs_draw = false;
                runtime.journal.previews.apply(done, store);
            }
            prompt_res = async {
                match runtime.prompt_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.prompt_rx = None;
                match prompt_res {
                    Some(Ok(hux_core::driver::PromptDispatch::CancelledBeforeSend)) => {
                        state.streaming = false;
                        runtime.journal.finish(store, hux_core::TurnStatus::Cancelled, Some("cancelled_before_send"));
                        runtime.herdr.report_state(HerdrAgentState::Idle, Some(session_id), None);
                    }
                    Some(Err(err)) => {
                        handle_prompt_send_error(&err, store, session_id, state, runtime);
                    }
                    _ => {}
                }
            }
            bash_res = async {
                match runtime.bash_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.bash_rx = None;
                runtime.bash_abort_tx = None;
                state.running_bash = false;
                if let Some(res) = bash_res {
                    if !res.excluded {
                        state.pending_bash_context.push((res.command.clone(), res.output.clone()));
                    }
                    state.items.push(TranscriptItem::Bash {
                        command: res.command,
                        output: res.output,
                        exit_code: res.exit_code,
                        excluded_from_context: res.excluded,
                    });
                    state.scroll_from_bottom = 0;
                }
            }
            maybe_inbox = recv_inbox_message(&mut runtime.inbox) => {
                let pane_id = runtime
                    .herdr
                    .config()
                    .map(|c| c.pane_id.clone())
                    .unwrap_or_default();
                match maybe_inbox {
                    Some(InboxRequest::ChatSnapshot(req)) => {
                        // Not a state change: skip the redraw.
                        needs_draw = false;
                        let started = Instant::now();
                        if let Some(c) = state.conversation.as_deref_mut() {
                            c.native_view = true;
                        }
                        chat.sync(state);
                        let result = chat.snapshot(state, &pane_id, &req.params);
                        let sent = req.reply_tx.send(result).is_ok();
                        tracing::debug!(target: "hux_resize", pid = std::process::id(),
                            revision = chat.revision(), sent, build_us = started.elapsed().as_micros() as u64,
                            "native snapshot");
                    }
                    Some(InboxRequest::ChatAction(req)) => {
                        let res = handle_chat_action(
                            req.params,
                            &mut chat,
                            config,
                            factory,
                            cwd,
                            store,
                            session_id,
                            state,
                            runtime,
                        )
                        .await;
                        publish_chat_revision(&mut chat, state, runtime);
                        let _ = req.reply_tx.send(res);
                    }
                    Some(InboxRequest::Deliver(incoming)) => {
                        let res = handle_incoming_agent_message(
                            incoming.request,
                            &pane_id,
                            cwd,
                            store,
                            session_id,
                            state,
                            runtime,
                        )
                        .await;
                        let _ = incoming.reply_tx.send(res);
                    }
                    None => {
                        runtime.inbox = None;
                    }
                }
            }
            maybe_bridge = recv_bridge_action(&mut runtime.bridge_rx) => {
                match maybe_bridge {
                    Some(BridgeAction::Runtime(evt)) => {
                        handle_runtime_event(evt, DialogOrigin::PiBridge, state, runtime, store, session_id);
                    }
                    Some(BridgeAction::SendUserMessage { content }) => {
                        submit_prompt_text(
                            &content,
                            &content,
                            config,
                            factory,
                            cwd,
                            store,
                            session_id,
                            state,
                            runtime,
                        )
                        .await;
                    }
                    None => {
                        runtime.bridge_rx = None;
                    }
                }
            }
            maybe_evt = runtime.events_rx.recv(), if !state.provider_exited => {
                if let Some(evt) = maybe_evt {
                    let completed = matches!(evt, RuntimeEvent::TurnCompleted { .. })
                        || (!state.streaming && matches!(evt, RuntimeEvent::BackgroundTurnCompleted { .. }));
                    handle_runtime_event(evt, DialogOrigin::Driver, state, runtime, store, session_id);
                    if completed {
                        if let Some(ref b) = runtime.bridge {
                            b.notify_event("agent_end", serde_json::json!({})).await;
                        }
                    }
                } else {
                    state.provider_exited = true;
                    clear_monitors(state, &runtime.herdr);
                    runtime.journal.finish(store, hux_core::TurnStatus::Interrupted, Some("provider_exited"));
                    let was_streaming = state.streaming;
                    state.streaming = false;
                    state.push_notice(
                        "Provider process exited (send a prompt, or use /model or /handoff to reconnect).",
                        NoticeLevel::Warning,
                    );
                    if was_streaming {
                        runtime.herdr.report_state(
                            HerdrAgentState::Blocked,
                            Some(session_id),
                            Some("Provider exited unexpectedly"),
                        );
                    } else {
                        runtime.herdr.report_state(
                            HerdrAgentState::Idle,
                            Some(session_id),
                            None,
                        );
                    }
                }
            }
            maybe_input = term_events.next() => {
                match maybe_input {
                    Some(Ok(Event::Key(key))) => {
                        // Ctrl+G external editor needs terminal control, so intercept here.
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('g')
                            && state.picker.is_none()
                            && state.pending_approval.is_none()
                            && state.pending_dialog.is_none()
                        {
                            let _ = image_presenter.clear_all(terminal.backend_mut());
                            open_external_editor(terminal, state)?;
                            state.cell_metrics = CellMetrics::query_terminal();
                            image_presenter.mark_dirty();
                            state.refresh_autocomplete(cwd, store);
                            continue;
                        }
                        if handle_key_event(
                            key,
                            config,
                            factory,
                            store,
                            cwd,
                            session_id,
                            state,
                            runtime,
                        ).await? {
                            break;
                        }
                    }
                    Some(Ok(Event::Paste(pasted))) => {
                        handle_paste_event(&pasted, cwd, store, state);
                    }
                    Some(Ok(Event::Mouse(mouse))) => {
                        if let Some(copied) = handle_mouse_event(mouse, state, Instant::now()) {
                            copy_to_clipboard(terminal.backend_mut(), &copied);
                        }
                    }
                    Some(Ok(Event::Resize(cols, rows))) => {
                        let started = Instant::now();
                        state.clear_selection();
                        state.cell_metrics = CellMetrics::query_terminal();
                        tracing::debug!(target: "hux_resize", pid = std::process::id(), cols, rows,
                            revision = chat.revision(), metrics_us = started.elapsed().as_micros() as u64,
                            "terminal resize");
                        image_presenter.mark_dirty();
                    }
                    Some(Err(err)) => return Err(err.into()),
                    None => break,
                    _ => {}
                }
            }
        }
        // Observe the idle edge before starting a follow-up in this same loop
        // iteration. Otherwise a late Stop for the old turn can cancel the new
        // one. This also drains after failures, shell exits and cleared modals.
        if !state.streaming && !state.running_bash && !state.is_blocked() && !state.provider_exited
            && (!state.queued_followups.is_empty() || !state.queued_agent_messages.is_empty())
        {
            state.conversation_sync();
            publish_chat_revision(&mut chat, state, runtime);
            drain_queued_turns(config, factory, cwd, store, session_id, state, runtime).await;
        }
    }

    Ok(())
}

/// Esc semantics shared by the keyboard and `chat.action` cancel: abort a running `!` command
/// first, otherwise interrupt the streaming turn and restore queued messages to the editor.
/// Returns `false` when nothing was running.
async fn abort_running_work(state: &mut AppState, runtime: &mut ActiveRuntime) -> bool {
    if state.running_bash {
        if let Some(tx) = runtime.bash_abort_tx.take() {
            let _ = tx.send(());
        }
        state.set_notice("Aborted bash command");
        return true;
    }
    if state.streaming {
        if let Some(conversation) = state.conversation.as_deref_mut() {
            conversation.hush();
        }
        runtime.driver.cancel_pending_prompt();
        let native_cleared = runtime
            .driver
            .clear_queued_messages()
            .await
            .unwrap_or_default();
        let _ = runtime.driver.interrupt().await;
        restore_queued_to_editor(state, native_cleared);
        state.set_notice("Aborting...");
        return true;
    }
    false
}

/// Map a provider approval option to the decision the TUI sends for it.
fn approval_decision_for_option(
    opt: &hux_core::ApprovalOption,
    deny_reason: &str,
) -> ApprovalDecision {
    match opt.kind {
        ApprovalOptionKind::AllowOnce => ApprovalDecision::AllowOnce {
            option_id: Some(opt.id.clone()),
        },
        ApprovalOptionKind::AllowAlways => ApprovalDecision::AllowSession {
            option_id: Some(opt.id.clone()),
        },
        ApprovalOptionKind::RejectOnce | ApprovalOptionKind::RejectAlways => {
            ApprovalDecision::Deny {
                option_id: Some(opt.id.clone()),
                reason: Some(deny_reason.to_owned()),
            }
        }
    }
}

/// Answer the pending approval and clear the modal (keyboard and `chat.action`).
async fn resolve_pending_approval(
    request_id: &str,
    decision: ApprovalDecision,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    let _ = runtime.driver.respond_approval(request_id, decision).await;
    state.pending_approval = None;
    state.approval_selected = 0;
    runtime
        .herdr
        .report_state(HerdrAgentState::Working, Some(session_id), None);
}

/// Route a dialog response back to whichever component asked (driver or Pi bridge).
async fn send_dialog_response(
    dlg: &PendingUiDialog,
    resp: UiDialogResponse,
    runtime: &ActiveRuntime,
) {
    match dlg.origin {
        DialogOrigin::Driver => {
            let _ = runtime
                .driver
                .respond_ui_dialog(&dlg.request.request_id, resp)
                .await;
        }
        DialogOrigin::PiBridge => {
            if let Some(ref b) = runtime.bridge {
                let _ = b.respond_ui_dialog(&dlg.request.request_id, &resp);
            }
        }
    }
}

/// Runtime-owned inputs of the snapshot's `controls`.
fn chat_control_hints(runtime: &ActiveRuntime) -> chat::ControlHints {
    let mut discovering: Vec<String> = runtime.catalog.pending.iter().cloned().collect();
    discovering.sort();
    chat::ControlHints {
        native_commands: runtime.driver_kind == Some(DriverKind::PiRpc),
        discovering,
        unavailable: runtime.catalog.failed.iter().cloned().collect(),
    }
}

/// Most image follow-ups held at once (each up to `MAX_SUBMIT_IMAGES` normalized images).
const MAX_QUEUED_IMAGE_FOLLOWUPS: usize = 8;

/// Apply a native `submit_images` action: all images or none, never steered or reduced to
/// text. Uploads are validated, saved under Hux's paste directory and normalized exactly
/// like a TUI paste, then sent with their saved paths appended to the prompt. Idle: the turn
/// starts now. While a turn or modal is active: queued as an ordered follow-up and sent once,
/// when the provider is next idle (also after a Stop).
#[allow(clippy::too_many_arguments)]
async fn submit_chat_images(
    text: &str,
    images: &[hux_core::chat::ChatImageInput],
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> std::result::Result<hux_core::chat::ChatActionOutcome, hux_core::chat::ChatError> {
    use hux_core::chat::{ChatActionOutcome, ChatError, ChatErrorReason};

    if !runtime.driver.supports_image_prompts() {
        return Err(ChatError::new(
            ChatErrorReason::Unsupported,
            format!("{} does not accept image prompts", state.provider),
        ));
    }
    let busy = state.streaming || state.running_bash || state.has_pending_modal();
    if busy
        && state
            .queued_followups
            .iter()
            .filter(|f| f.has_images())
            .count()
            >= MAX_QUEUED_IMAGE_FOLLOWUPS
    {
        return Err(ChatError::new(
            ChatErrorReason::Busy,
            format!(
                "{MAX_QUEUED_IMAGE_FOLLOWUPS} image follow-ups are already queued; \
                 send more when the current turn finishes"
            ),
        ));
    }
    let accepted =
        chat_images::accept_all(images, &chat_images::upload_dir()).map_err(ChatError::invalid)?;
    let queued = QueuedImagePrompt {
        text: text.trim().to_owned(),
        prompt: chat_images::prompt_with_markers(text, &accepted),
        names: accepted.iter().map(|a| a.name.clone()).collect(),
        attachments: accepted.into_iter().map(|a| a.attachment).collect(),
    };
    if busy {
        state.queued_followups.push(QueuedFollowUp::Images(queued));
        return Ok(ChatActionOutcome::Queued);
    }
    state.scroll_from_bottom = 0;
    send_image_prompt(queued, config, factory, cwd, store, session_id, state, runtime).await
}

/// Saved paths of a queued image prompt, for notices.
fn queued_image_paths(queued: &QueuedImagePrompt) -> String {
    let paths: Vec<&str> = queued
        .attachments
        .iter()
        .filter_map(|a| a.path.as_deref())
        .collect();
    if paths.is_empty() {
        "not saved".to_owned()
    } else {
        paths.join(", ")
    }
}

/// Send an accepted image prompt once, with its images, while idle. Reports whether the
/// provider started the turn; a refusal is shown in the transcript and never retried.
#[allow(clippy::too_many_arguments)]
async fn send_image_prompt(
    queued: QueuedImagePrompt,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> std::result::Result<hux_core::chat::ChatActionOutcome, hux_core::chat::ChatError> {
    use hux_core::chat::{ChatActionOutcome, ChatError, ChatErrorReason};

    let QueuedImagePrompt {
        prompt,
        attachments,
        names,
        ..
    } = queued;
    let before = state.items.len();
    submit_prompt_with_named_images(
        &prompt,
        &prompt,
        attachments,
        names.clone(),
        true,
        config,
        factory,
        cwd,
        store,
        session_id,
        state,
        runtime,
    )
    .await;
    let pushed = (before..state.items.len())
        .find(|&i| matches!(state.items[i], TranscriptItem::User { .. }));
    if let Some(index) = pushed {
        state.items.name_images(index, names);
    }
    if state.streaming {
        return Ok(ChatActionOutcome::Started);
    }
    let error = state.items[before..].iter().rev().find_map(|item| match item {
        TranscriptItem::System {
            text,
            level: NoticeLevel::Error,
        } => Some(text.clone()),
        _ => None,
    });
    let detail = match (error, pushed) {
        (Some(error), _) => error,
        // A Pi extension consumed the prompt: its images went nowhere.
        (None, None) => "an extension handled the prompt; the images were not sent".to_owned(),
        (None, Some(_)) => "the provider did not start the turn".to_owned(),
    };
    Err(ChatError::new(ChatErrorReason::Rejected, detail))
}

/// Advance the chat revision and wake snapshot long-polls when anything changed.
fn publish_chat_revision(
    chat: &mut chat::ChatPublisher,
    state: &AppState,
    runtime: &ActiveRuntime,
) {
    chat.set_hints(chat_control_hints(runtime));
    chat.image_prompts = runtime.driver.supports_image_prompts();
    if chat.sync(state)
        && let Some(ref inbox) = runtime.inbox
    {
        inbox.publish_chat_revision(chat.epoch(), chat.revision());
    }
}

/// Apply a typed `chat.action` from the inbox socket using the same handlers as the keyboard.
///
/// Order of checks: a repeated `action_id` returns the stored result without re-applying
/// (safe for reconnect retries); then session and epoch must match; then the action's target
/// (turn, approval or dialog `request_id`) must still be current.
#[allow(clippy::too_many_arguments)]
async fn handle_chat_action(
    params: hux_core::chat::ChatActionParams,
    chat: &mut chat::ChatPublisher,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &mut PathBuf,
    store: &SessionStore,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> std::result::Result<hux_core::chat::ChatActionResult, hux_core::chat::ChatError> {
    use hux_core::chat::{
        ChatAction, ChatActionOutcome, ChatActionResult, ChatApprovalDecision, ChatDelivery,
        ChatDialogResponse, ChatError, ChatErrorReason, CHAT_PROTOCOL,
    };

    chat.image_prompts = runtime.driver.supports_image_prompts();
    chat.sync(state);
    // Read-only and fast: served at any time (also mid-turn) and never stored in the ledger,
    // so a retry simply lists again.
    if let ChatAction::ListDirectories { path } = &params.action {
        if params.session_id != state.session_id {
            return Err(ChatError::new(
                ChatErrorReason::StaleSession,
                format!("live session is {}", state.session_id),
            ));
        }
        let listing = list_directories_bounded_time(path.clone()).await?;
        return Ok(ChatActionResult {
            protocol: CHAT_PROTOCOL,
            session_id: params.session_id,
            epoch: params.epoch,
            action_id: params.action_id,
            duplicate: false,
            accepted: true,
            outcome: ChatActionOutcome::Listed,
            revision: chat.revision(),
            turn: chat.turn(),
            notice: None,
            next_session_id: None,
            next_epoch: None,
            directories: Some(listing),
        });
    }
    if let Some(previous) = chat.ledger.get(&params.action_id) {
        let mut dup = previous.clone();
        dup.duplicate = true;
        return Ok(dup);
    }
    if params.session_id != state.session_id {
        return Err(ChatError::new(
            ChatErrorReason::StaleSession,
            format!("live session is {}", state.session_id),
        ));
    }
    if params.epoch != chat.epoch() {
        return Err(ChatError::new(
            ChatErrorReason::StaleEpoch,
            "conversation epoch changed; refetch the snapshot",
        ));
    }

    let mut notice = None;
    let outcome = match params.action {
        control @ (ChatAction::SetModel { .. }
        | ChatAction::SetThinking { .. }
        | ChatAction::Command { .. }
        | ChatAction::RefreshModels) => {
            let (outcome, text) = apply_chat_control(
                control, chat, config, factory, cwd, store, session_id, state, runtime,
            )
            .await?;
            notice = text;
            outcome
        }
        ChatAction::Submit { text, delivery } => {
            let text = text.trim().to_owned();
            if state.has_pending_modal() || state.running_bash {
                // Keep follow-ups in order until the modal or shell command finishes.
                state.queued_followups.push(QueuedFollowUp::Text(text));
                ChatActionOutcome::Queued
            } else if state.streaming {
                if delivery == Some(ChatDelivery::FollowUp) {
                    queue_follow_up_message(&text, state, runtime).await;
                    ChatActionOutcome::Queued
                } else {
                    let before = state.queued_steering.len();
                    queue_steering_message(&text, state, runtime).await;
                    if state.queued_steering.len() > before {
                        ChatActionOutcome::Steered
                    } else {
                        ChatActionOutcome::Queued
                    }
                }
            } else {
                state.scroll_from_bottom = 0;
                submit_prompt_text(
                    &text, &text, config, factory, cwd, store, session_id, state, runtime,
                )
                .await;
                if state.streaming {
                    ChatActionOutcome::Started
                } else {
                    ChatActionOutcome::Handled
                }
            }
        }
        ChatAction::SubmitImages { text, images } => {
            submit_chat_images(
                &text, &images, config, factory, cwd, store, session_id, state, runtime,
            )
            .await?
        }
        ChatAction::Cancel { turn } => {
            if turn != chat.turn() {
                return Err(ChatError::new(
                    ChatErrorReason::StaleRequest,
                    format!("turn {turn} is not the current turn ({})", chat.turn()),
                ));
            }
            if !abort_running_work(state, runtime).await {
                return Err(ChatError::new(
                    ChatErrorReason::NotStreaming,
                    "no turn or command is running",
                ));
            }
            ChatActionOutcome::Cancelled
        }
        ChatAction::Approval {
            request_id,
            option_id,
            decision,
            reason,
        } => {
            let Some(req) = state
                .pending_approval
                .clone()
                .filter(|r| r.request_id == request_id)
            else {
                return Err(ChatError::new(
                    ChatErrorReason::StaleRequest,
                    format!("approval {request_id} is not pending"),
                ));
            };
            let reason = reason.unwrap_or_else(|| "denied remotely".to_owned());
            let find_kind = |kinds: &[ApprovalOptionKind]| {
                req.options.iter().find(|o| kinds.contains(&o.kind))
            };
            let resolved = if let Some(option_id) = option_id {
                let Some(opt) = req.options.iter().find(|o| o.id == option_id) else {
                    return Err(ChatError::invalid(format!(
                        "option {option_id} is not offered"
                    )));
                };
                let consistent = match decision {
                    None => true,
                    Some(ChatApprovalDecision::AllowOnce) => opt.kind == ApprovalOptionKind::AllowOnce,
                    Some(ChatApprovalDecision::AllowSession) => {
                        opt.kind == ApprovalOptionKind::AllowAlways
                    }
                    Some(ChatApprovalDecision::Deny) => matches!(
                        opt.kind,
                        ApprovalOptionKind::RejectOnce | ApprovalOptionKind::RejectAlways
                    ),
                    Some(ChatApprovalDecision::Cancel) => false,
                };
                if !consistent {
                    return Err(ChatError::invalid("decision does not match option kind"));
                }
                approval_decision_for_option(opt, &reason)
            } else {
                match decision {
                    Some(ChatApprovalDecision::AllowOnce) => ApprovalDecision::AllowOnce {
                        option_id: find_kind(&[ApprovalOptionKind::AllowOnce])
                            .map(|o| o.id.clone()),
                    },
                    Some(ChatApprovalDecision::AllowSession) => {
                        let opt = find_kind(&[ApprovalOptionKind::AllowAlways]);
                        if opt.is_none() && !req.options.is_empty() {
                            return Err(ChatError::invalid(
                                "provider does not offer session-wide approval",
                            ));
                        }
                        ApprovalDecision::AllowSession {
                            option_id: opt.map(|o| o.id.clone()),
                        }
                    }
                    Some(ChatApprovalDecision::Deny) => ApprovalDecision::Deny {
                        option_id: find_kind(&[ApprovalOptionKind::RejectOnce])
                            .or_else(|| find_kind(&[ApprovalOptionKind::RejectAlways]))
                            .map(|o| o.id.clone()),
                        reason: Some(reason),
                    },
                    Some(ChatApprovalDecision::Cancel) | None => ApprovalDecision::Cancel,
                }
            };
            resolve_pending_approval(&request_id, resolved, session_id, state, runtime).await;
            ChatActionOutcome::Resolved
        }
        ChatAction::Dialog {
            request_id,
            response,
        } => {
            let Some(dlg) = state
                .pending_dialog
                .take_if(|d| d.request.request_id == request_id)
            else {
                return Err(ChatError::new(
                    ChatErrorReason::StaleRequest,
                    format!("dialog {request_id} is not pending"),
                ));
            };
            let resp = match (dlg.request.kind, response) {
                (_, ChatDialogResponse::Cancelled) => Some(UiDialogResponse::Cancelled),
                (UiDialogKind::Confirm, ChatDialogResponse::Confirmed { confirmed }) => {
                    Some(UiDialogResponse::Confirmed { confirmed })
                }
                (UiDialogKind::Select, ChatDialogResponse::Value { value })
                    if dlg.request.options.contains(&value) =>
                {
                    Some(UiDialogResponse::Value { value })
                }
                (UiDialogKind::Input | UiDialogKind::Editor, ChatDialogResponse::Value { value }) => {
                    Some(UiDialogResponse::Value { value })
                }
                _ => None,
            };
            let Some(resp) = resp else {
                state.pending_dialog = Some(dlg);
                return Err(ChatError::invalid(
                    "response does not fit the dialog kind or options",
                ));
            };
            send_dialog_response(&dlg, resp, runtime).await;
            ChatActionOutcome::Resolved
        }
        ChatAction::SetDirectory { path } => {
            // Boxed: the restart path is large and rare; keep the event-loop future small.
            let (outcome, text) = Box::pin(set_chat_directory(
                &path, config, factory, cwd, store, session_id, state, runtime,
            ))
            .await?;
            notice = Some(text);
            outcome
        }
        ChatAction::ListDirectories { .. } => unreachable!("answered above"),
    };

    chat.set_hints(chat_control_hints(runtime));
    state.conversation_sync();
    chat.sync(state);
    // `session_id`/`epoch` echo what the viewer acted on (keeld checks them); a replaced
    // session or reset history is reported separately.
    let replaced = state.session_id != params.session_id || chat.epoch() != params.epoch;
    let outcome = if replaced && outcome == ChatActionOutcome::Applied {
        ChatActionOutcome::SessionChanged
    } else {
        outcome
    };
    let result = ChatActionResult {
        protocol: CHAT_PROTOCOL,
        session_id: params.session_id,
        epoch: params.epoch,
        action_id: params.action_id,
        duplicate: false,
        accepted: true,
        outcome,
        revision: chat.revision(),
        turn: chat.turn(),
        notice,
        next_session_id: replaced.then(|| state.session_id.clone()),
        next_epoch: replaced.then(|| chat.epoch().to_owned()),
        directories: None,
    };
    chat.ledger.record(result.clone());
    Ok(result)
}

/// Apply `set_model`, `set_thinking`, `command` and `refresh_models` through the same slash
/// command handlers as the keyboard. Only choices advertised in the snapshot's `controls` are
/// accepted; nothing is ever forwarded to the provider as a prompt unless it is an advertised
/// prompt, skill, extension or provider command that the TUI would run the same way.
#[allow(clippy::too_many_arguments)]
async fn apply_chat_control(
    action: hux_core::chat::ChatAction,
    chat: &chat::ChatPublisher,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    store: &SessionStore,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> std::result::Result<
    (hux_core::chat::ChatActionOutcome, Option<String>),
    hux_core::chat::ChatError,
> {
    use hux_core::chat::{
        ChatAction, ChatActionOutcome, ChatCommandArgs, ChatError, ChatErrorReason,
    };

    let busy = state.streaming || state.running_bash || state.has_pending_modal();
    let busy_err = || {
        ChatError::new(
            ChatErrorReason::Busy,
            "wait until the current turn, command, approval or dialog finishes",
        )
    };
    let model_command = |value: &str, state: &AppState| {
        let controls = chat.controls(state);
        let offered = controls.model.options.iter().any(|o| o.value == value)
            || controls.model.current.as_deref() == Some(value);
        if offered {
            Ok((
                SlashCommand::Model(Some(value.to_owned())),
                format!("/model {value}"),
            ))
        } else {
            Err(ChatError::invalid(format!(
                "model {value} is not offered; pick from controls.model.options or send refresh_models"
            )))
        }
    };
    let thinking_command = |level: &str, state: &AppState| {
        let ok = level
            .parse::<ThinkingLevel>()
            .is_ok_and(|l| state.available_thinking_levels.contains(&l));
        if ok {
            Ok((
                SlashCommand::Thinking(Some(level.to_owned())),
                format!("/thinking {level}"),
            ))
        } else {
            let levels: Vec<&str> = state
                .available_thinking_levels
                .iter()
                .map(|l| l.as_str())
                .collect();
            Err(ChatError::invalid(format!(
                "thinking level {level} is not offered ({})",
                levels.join(", ")
            )))
        }
    };

    let (cmd, raw) = match action {
        ChatAction::RefreshModels => {
            state.cached_providers = check_providers_health(config);
            refresh_catalog(config, factory, cwd, state, runtime, true);
            return Ok((ChatActionOutcome::Applied, None));
        }
        ChatAction::SetModel { model } => {
            if busy {
                return Err(busy_err());
            }
            model_command(&model, state)?
        }
        ChatAction::SetThinking { level } => thinking_command(&level, state)?,
        ChatAction::Command { name, args } => {
            let commands = chat::remote_commands(state, chat.hints());
            let Some(spec) = chat::find_command(&commands, &name) else {
                return Err(ChatError::new(
                    ChatErrorReason::UnsupportedCommand,
                    format!("/{name} is not available remotely; see controls.commands"),
                ));
            };
            let args = args
                .as_deref()
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_owned);
            match (spec.args, &args) {
                (ChatCommandArgs::None, Some(_)) => {
                    return Err(ChatError::invalid(format!(
                        "/{} takes no arguments",
                        spec.name
                    )));
                }
                (ChatCommandArgs::Required, None) => {
                    return Err(ChatError::invalid(format!(
                        "/{} needs an argument{}",
                        spec.name,
                        spec.arg_hint
                            .as_deref()
                            .map(|h| format!(" {h}"))
                            .unwrap_or_default()
                    )));
                }
                _ => {}
            }
            if spec.idle_only && busy {
                return Err(busy_err());
            }
            let raw = match &args {
                Some(a) => format!("/{} {a}", spec.name),
                None => format!("/{}", spec.name),
            };
            if spec.source == "builtin" {
                match (spec.name.as_str(), args.as_deref()) {
                    ("model", Some(value)) => model_command(value, state)?,
                    ("thinking", Some(level)) => thinking_command(level, state)?,
                    _ => {
                        let cmd = parse_slash_command(&raw).filter(|c| {
                            matches!(
                                c,
                                SlashCommand::Handoff(Some(_))
                                    | SlashCommand::Compact(_)
                                    | SlashCommand::NewSession
                                    | SlashCommand::Name(_)
                                    | SlashCommand::SessionInfo
                                    | SlashCommand::Providers
                                    | SlashCommand::Subagents
                                    | SlashCommand::Skills
                                    | SlashCommand::Reload
                                    | SlashCommand::Hotkeys
                                    | SlashCommand::Conversation(_)
                                    | SlashCommand::Details
                            )
                        });
                        let Some(cmd) = cmd else {
                            return Err(ChatError::new(
                                ChatErrorReason::UnsupportedCommand,
                                format!("/{} is not available remotely", spec.name),
                            ));
                        };
                        (cmd, raw)
                    }
                }
            } else {
                let cmd = SlashCommand::Custom {
                    name: spec.name.clone(),
                    args: args.unwrap_or_default(),
                };
                (cmd, raw)
            }
        }
        _ => unreachable!("only control actions reach apply_chat_control"),
    };

    let before = state.items.len();
    let was_streaming = state.streaming;
    let previous_notice = state.transient_notice.take();
    let quit = handle_slash_command(
        cmd, &raw, config, factory, store, cwd, session_id, state, runtime,
    )
    .await
    .map_err(|e| ChatError::new(ChatErrorReason::CommandFailed, e.to_string()))?;
    debug_assert!(!quit, "remote commands never quit");
    let notice = state.transient_notice.clone();
    if notice.is_none() {
        state.transient_notice = previous_notice;
    }
    if let Some(err) = state.items.iter().skip(before).find_map(|item| match item {
        TranscriptItem::System {
            text,
            level: NoticeLevel::Error,
        } => Some(text.clone()),
        _ => None,
    }) {
        return Err(ChatError::new(ChatErrorReason::CommandFailed, err));
    }
    // A prompt template, skill or provider command may start a turn.
    let outcome = if state.streaming && !was_streaming {
        ChatActionOutcome::Started
    } else {
        ChatActionOutcome::Applied
    };
    Ok((outcome, notice))
}

/// Handle a terminal mouse event (wheel scroll or click-and-drag text selection).
/// Returns `Some(text)` when a drag or multi-click finishes over non-empty text and should be
/// copied to the clipboard.
fn handle_mouse_event(mouse: MouseEvent, state: &mut AppState, now: Instant) -> Option<String> {
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            state.clear_idle_selection();
            if let Some(picker) = state.picker.as_mut() {
                picker.move_up();
            } else {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(3);
            }
            None
        }
        MouseEventKind::ScrollDown => {
            state.clear_idle_selection();
            if let Some(picker) = state.picker.as_mut() {
                picker.move_down();
            } else {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(3);
            }
            None
        }
        MouseEventKind::Down(MouseButton::Left) => {
            state.begin_selection(mouse.column, mouse.row, now);
            None
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            state.update_selection(mouse.column, mouse.row);
            None
        }
        MouseEventKind::Up(MouseButton::Left) => {
            state.finish_selection(mouse.column, mouse.row, now)
        }
        _ => None,
    }
}

fn sanitize_single_line_paste(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim_end_matches('\n');
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn sanitize_editor_paste(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim_end_matches('\n');
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn handle_paste_event(text: &str, cwd: &Path, store: &SessionStore, state: &mut AppState) {
    state.clear_idle_selection();
    if state.pending_approval.is_some() {
        return;
    }
    if let Some(dlg) = state.pending_dialog.as_mut() {
        if matches!(dlg.request.kind, UiDialogKind::Input | UiDialogKind::Editor) {
            let cleaned = sanitize_single_line_paste(text);
            dlg.text_input.push_str(&cleaned);
        }
        return;
    }
    if let Some(picker) = state.picker.as_mut() {
        let cleaned = sanitize_single_line_paste(text);
        if !cleaned.is_empty() {
            picker.insert_str(&cleaned);
        }
        return;
    }
    let cleaned = sanitize_editor_paste(text);
    if cleaned.is_empty() {
        return;
    }
    state.editor.insert_str(&cleaned);
    state.refresh_autocomplete(cwd, store);
}

/// Suspend raw mode, open current editor text in `$VISUAL` / `$EDITOR` / `nano`, and restore TUI (`Ctrl+G`).
fn open_external_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut AppState,
) -> Result<()> {
    let editor_cmd = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "nano".to_owned());

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_path = std::env::temp_dir().join(format!("hux-edit-{}-{stamp}.md", std::process::id()));
    std::fs::write(&tmp_path, &state.editor.text)?;

    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal.show_cursor();

    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor_cmd} \"$1\""))
        .arg("hux-editor")
        .arg(&tmp_path)
        .status();

    let _ = enable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    );
    let _ = terminal.clear();

    if status.is_ok_and(|s| s.success())
        && let Ok(updated) = std::fs::read_to_string(&tmp_path)
    {
        let trimmed = updated.trim_end_matches('\n').to_owned();
        state.editor.set_text(trimmed);
    }
    let _ = std::fs::remove_file(&tmp_path);
    Ok(())
}

fn monitoring(state: &AppState) -> bool {
    hux_core::events::MONITOR_KEYS
        .iter()
        .any(|key| state.status_badges.contains_key(*key))
}

fn flush_monitor_clear(state: &mut AppState, reporter: &HerdrReporter) {
    if state.monitor_clear_at.take().is_some() {
        reporter.report_monitoring(false);
    }
}

fn clear_monitors(state: &mut AppState, reporter: &HerdrReporter) {
    state.background_turn = false;
    if state.monitor_clear_at.take().is_some() || monitoring(state) {
        for key in hux_core::events::MONITOR_KEYS {
            state.status_badges.remove(key);
        }
        reporter.report_monitoring(false);
    }
}

fn handle_runtime_event(
    event: RuntimeEvent,
    origin: DialogOrigin,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
    store: &SessionStore,
    session_id: &str,
) {
    let foreground = matches!(event, RuntimeEvent::TurnCompleted { .. });
    match event {
        RuntimeEvent::SessionStarted {
            provider,
            native_session_id,
            model,
        } => {
            let mut reported = false;
            if model.is_some() {
                state.model.clone_from(&model);
                state.sync_context_window_from_models();
                runtime
                    .herdr
                    .report_metadata(&state.provider, state.model.as_deref());
                reported = true;
            }
            if !reported && !provider.is_empty() {
                let effective = if state.provider == "auto" {
                    provider.as_str()
                } else {
                    state.provider.as_str()
                };
                runtime
                    .herdr
                    .report_metadata(effective, state.model.as_deref());
            }
            let _ = store.update_session_runtime(
                session_id,
                &state.provider,
                model.as_deref(),
                native_session_id.as_deref(),
            );
        }
        RuntimeEvent::TextDelta { text } => {
            runtime.assistant_buf.push_str(&text);
            runtime
                .journal
                .ensure_open(store, session_id, &state.provider, state.model.as_deref());
            runtime.journal.text(&text);
            state.append_text_delta(&text);
        }
        RuntimeEvent::ThinkingDelta { text } => {
            state.append_thinking_delta(&text);
        }
        RuntimeEvent::ToolCall {
            id,
            title,
            kind,
            status,
            input,
            output,
            images,
        } => {
            maybe_record_subagent_from_tool(state, &title, kind.as_deref(), status, output.as_deref());
            runtime
                .journal
                .ensure_open(store, session_id, &state.provider, state.model.as_deref());
            runtime.journal.tool(
                store,
                &id,
                &title,
                kind.as_deref(),
                status,
                input.as_ref(),
                output.as_deref(),
            );
            if let Some(turn) = runtime.journal.turn_id().map(str::to_owned) {
                runtime.journal.previews.tool(session_id, &turn, &id, &images);
            }
            state.upsert_tool(&id, &title, kind, status, input, output, images);
        }
        RuntimeEvent::ApprovalRequested(req) => {
            runtime.journal.flush(store);
            let herdr_msg = format_approval_message(&req);
            state.approval_selected = 0;
            state.pending_approval = Some(req);
            runtime.herdr.report_state(
                HerdrAgentState::Blocked,
                Some(session_id),
                Some(&herdr_msg),
            );
        }
        RuntimeEvent::Usage(usage_stats) => {
            state.telemetry.record(&usage_stats);
        }
        RuntimeEvent::RateLimit(rl) => {
            if is_blocking_rate_limit(&rl) {
                state.push_notice(format_rate_limit_message(&rl), NoticeLevel::Warning);
                runtime.turn_blocked_by_error = true;
                state.rate_limit_blocked = true;
                let herdr_msg = format_rate_limit_message(&rl);
                runtime.herdr.report_state(
                    HerdrAgentState::Blocked,
                    Some(session_id),
                    Some(&herdr_msg),
                );
            } else {
                state.rate_limit_blocked = false;
            }
        }
        RuntimeEvent::Notice { level, message } => {
            let lvl = match level.to_ascii_lowercase().as_str() {
                "error" => NoticeLevel::Error,
                "warning" | "warn" => NoticeLevel::Warning,
                "info" => NoticeLevel::Info,
                _ => NoticeLevel::Muted,
            };
            state.push_notice(message, lvl);
        }
        RuntimeEvent::UiStatus { key, text } => {
            let was_monitoring = monitoring(state);
            if let Some(val) = text.filter(|s| !s.trim().is_empty()) {
                state.status_badges.insert(key, val);
            } else {
                state.status_badges.remove(&key);
            }
            let active = monitoring(state);
            if was_monitoring != active {
                // Pi clears the badge just before agent_start. Coalesce that gap
                // so observers don't get a spurious Done notification on wake.
                if !active && !state.streaming {
                    state.monitor_clear_at = Some(Instant::now() + Duration::from_millis(200));
                } else {
                    state.monitor_clear_at = None;
                    runtime.herdr.report_monitoring(active);
                }
            }
        }
        RuntimeEvent::UiWidget {
            key,
            lines,
            placement,
        } => {
            let map = match placement {
                UiWidgetPlacement::AboveEditor => &mut state.above_widgets,
                UiWidgetPlacement::BelowEditor => &mut state.below_widgets,
            };
            match lines {
                Some(l) if !l.is_empty() => {
                    map.insert(key, l);
                }
                _ => {
                    map.remove(&key);
                }
            }
        }
        RuntimeEvent::UiTitle { title } => {
            emit_terminal_title(&title);
        }
        RuntimeEvent::SessionTitle { title } => {
            if runtime.title.config.enabled
                && runtime.title.config.from_harness
                && runtime.title.source != TitleSource::Manual
                // Pi replays our own set_session_name on resume, not a new harness title.
                && !(matches!(runtime.title.source, TitleSource::Autotitle | TitleSource::Refined)
                    && state.session_name.as_deref() == Some(title.trim()))
                && let Some(clean) =
                    sanitize_title(&title, runtime.title.config.effective_max_chars())
            {
                apply_session_title(
                    &clean,
                    TitleSource::Harness,
                    state,
                    runtime,
                    store,
                    session_id,
                );
            }
        }
        RuntimeEvent::SetEditorText { text } => {
            state.editor.set_text(text);
        }
        RuntimeEvent::UiDialogRequested(req) => {
            runtime.journal.flush(store);
            let initial_text = req.prefill.clone().unwrap_or_default();
            state.pending_dialog = Some(PendingUiDialog {
                request: req,
                origin,
                selected: 0,
                text_input: initial_text,
            });
        }
        RuntimeEvent::Error { message, fatal } => {
            state.push_notice(format!("Error: {message}"), NoticeLevel::Error);
            if fatal || is_rate_limit_error_message(&message) {
                runtime.turn_blocked_by_error = true;
                if is_rate_limit_error_message(&message) {
                    state.rate_limit_blocked = true;
                }
                let herdr_msg = format_error_message(&message);
                runtime.herdr.report_state(
                    HerdrAgentState::Blocked,
                    Some(session_id),
                    Some(&herdr_msg),
                );
            }
        }
        RuntimeEvent::BackgroundTurnStarted => {
            if !state.streaming {
                state.background_turn = true;
                state.new_reply = true;
                state.conversation_begin(None);
                runtime.journal.begin(
                    store,
                    session_id,
                    "background",
                    &state.provider,
                    state.model.as_deref(),
                );
            }
            if !state.streaming && state.pending_approval.is_none() {
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Working, Some(session_id), None);
                flush_monitor_clear(state, &runtime.herdr);
            }
        }
        // A previously queued wake must never settle a new user prompt.
        RuntimeEvent::BackgroundTurnCompleted { .. } if state.streaming => {}
        RuntimeEvent::BackgroundTurnCompleted { stop_reason, usage }
        | RuntimeEvent::TurnCompleted { stop_reason, usage } => {
            if state.pending_dialog.as_ref().is_some_and(|d| {
                matches!(d.origin, DialogOrigin::Driver) && d.request.request_id.starts_with("codex-question-")
            }) {
                state.pending_dialog = None;
            }
            flush_monitor_clear(state, &runtime.herdr);
            state.background_turn = false;
            state.streaming = false;
            state.queued_steering.clear();
            if let Some(u) = usage {
                state.telemetry.record(&u);
            }
            // The streamed parts are already saved; settle the turn.
            runtime.journal.finish_for_stop(store, &stop_reason);
            state.conversation_finish(conversation::Ending::from(&stop_reason));
            if !runtime.assistant_buf.is_empty() {
                if foreground
                    && stop_reason == StopReason::EndTurn
                    && !runtime.assistant_buf.trim().is_empty()
                {
                    consider_refinement(state, runtime, store, session_id);
                }
                runtime.assistant_buf.clear();
            }
            let keep_blocked = matches!(stop_reason, StopReason::Error | StopReason::TransportLost)
                && runtime.turn_blocked_by_error;
            runtime.turn_blocked_by_error = false;
            if !keep_blocked {
                state.rate_limit_blocked = false;
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Idle, Some(session_id), None);
            }
        }
        RuntimeEvent::ProviderExtension { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_key_event(
    key: KeyEvent,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> Result<bool> {
    state.clear_idle_selection();

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // Clear transient notice on any ordinary key press (except second Ctrl+C check below).
    if !(ctrl && key.code == KeyCode::Char('c')) {
        state.ctrl_c_armed_at = None;
        state.clear_notice();
    }

    // 1. Inline extension UI dialog takes priority.
    if let Some(mut dlg) = state.pending_dialog.take() {
        let mut response: Option<UiDialogResponse> = None;
        match dlg.request.kind {
            UiDialogKind::Confirm => match key.code {
                KeyCode::Char('y' | 'Y') => {
                    response = Some(UiDialogResponse::Confirmed { confirmed: true });
                }
                KeyCode::Char('n' | 'N') => {
                    response = Some(UiDialogResponse::Confirmed { confirmed: false });
                }
                KeyCode::Enter => {
                    response = Some(UiDialogResponse::Confirmed {
                        confirmed: dlg.selected == 0,
                    });
                }
                KeyCode::Left | KeyCode::Up | KeyCode::Char('k') => dlg.selected = 0,
                KeyCode::Right | KeyCode::Down | KeyCode::Char('j') => dlg.selected = 1,
                KeyCode::Esc => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Char('c') if ctrl => response = Some(UiDialogResponse::Cancelled),
                _ => {}
            },
            UiDialogKind::Select => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    dlg.selected = dlg.selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if !dlg.request.options.is_empty() {
                        dlg.selected = (dlg.selected + 1).min(dlg.request.options.len() - 1);
                    }
                }
                KeyCode::Enter => {
                    if let Some(val) = dlg.request.options.get(dlg.selected) {
                        response = Some(UiDialogResponse::Value { value: val.clone() });
                    } else {
                        response = Some(UiDialogResponse::Cancelled);
                    }
                }
                KeyCode::Esc => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Char('c') if ctrl => response = Some(UiDialogResponse::Cancelled),
                _ => {}
            },
            UiDialogKind::Input | UiDialogKind::Editor => match key.code {
                KeyCode::Enter => {
                    response = Some(UiDialogResponse::Value {
                        value: dlg.text_input.clone(),
                    });
                }
                KeyCode::Esc => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Char('c') if ctrl => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Backspace => {
                    dlg.text_input.pop();
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    dlg.text_input.push(c);
                }
                _ => {}
            },
        }

        if let Some(resp) = response {
            send_dialog_response(&dlg, resp, runtime).await;
        } else {
            state.pending_dialog = Some(dlg);
        }
        return Ok(false);
    }

    // 2. Inline tool approval prompt (only when a wrapped non-Pi driver explicitly prompts).
    if let Some(req) = state.pending_approval.clone() {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                state.approval_selected = state.approval_selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !req.options.is_empty() {
                    state.approval_selected =
                        (state.approval_selected + 1).min(req.options.len() - 1);
                }
            }
            KeyCode::Enter => {
                let decision = req.options.get(state.approval_selected).map_or(
                    ApprovalDecision::Cancel,
                    |opt| approval_decision_for_option(opt, "denied in TUI"),
                );
                resolve_pending_approval(&req.request_id, decision, session_id, state, runtime)
                    .await;
            }
            KeyCode::Char('y' | 'Y') => {
                resolve_pending_approval(
                    &req.request_id,
                    ApprovalDecision::AllowOnce { option_id: None },
                    session_id,
                    state,
                    runtime,
                )
                .await;
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                resolve_pending_approval(
                    &req.request_id,
                    ApprovalDecision::Deny {
                        option_id: None,
                        reason: Some("denied by user".to_owned()),
                    },
                    session_id,
                    state,
                    runtime,
                )
                .await;
            }
            _ => {}
        }
        return Ok(false);
    }

    if state.cached_providers.is_empty() {
        state.cached_providers = check_providers_health(config);
        seed_handoff_caches(config, store, state);
    }

    // 3. Inline Pi-style interactive selector (`/model`, `/thinking`, `/provider`, `/handoff`, `/resume`, `/settings`, `/theme`, `/mcp`).
    if state.picker.is_some() {
        return handle_picker_key(key, config, factory, store, cwd, session_id, state, runtime)
            .await;
    }

    // 4. Pi Global Application Shortcuts
    // Escape: abort running bash, abort streaming (restoring queued msgs), or dismiss autocomplete.
    if key.code == KeyCode::Esc {
        if state.autocomplete.is_visible() {
            state.autocomplete.dismiss(&state.editor.text);
            return Ok(false);
        }
        abort_running_work(state, runtime).await;
        return Ok(false);
    }

    // Ctrl+C: Pi's exact clear-first / double-press-to-exit behavior.
    if ctrl && key.code == KeyCode::Char('c') {
        if !state.editor.is_empty() {
            state.editor.clear();
            state.clear_draft_images();
            state.ctrl_c_armed_at = None;
            state.refresh_autocomplete(cwd, store);
            return Ok(false);
        }
        if let Some(armed) = state.ctrl_c_armed_at
            && armed.elapsed() <= Duration::from_millis(1800)
        {
            return Ok(true);
        }
        state.ctrl_c_armed_at = Some(Instant::now());
        state.set_notice("Press Ctrl+C again to exit");
        return Ok(false);
    }

    // Ctrl+D: Exit when editor empty; otherwise delete character forward (exact Pi behavior).
    if ctrl && key.code == KeyCode::Char('d') {
        if state.editor.is_empty() {
            return Ok(true);
        }
        state.editor.delete_forward();
        state.refresh_autocomplete(cwd, store);
        return Ok(false);
    }

    // Shift+Tab (BackTab) or Ctrl+Shift+Tab: Cycle thinking level and forward to driver!
    if key.code == KeyCode::BackTab || (key.code == KeyCode::Tab && shift) {
        cycle_thinking_level(state, runtime).await;
        return Ok(false);
    }

    // Ctrl+L: Open model selector (`/model`).
    if ctrl && key.code == KeyCode::Char('l') {
        return handle_slash_command(
            SlashCommand::Model(None),
            "/model",
            config,
            factory,
            store,
            cwd,
            session_id,
            state,
            runtime,
        )
        .await;
    }

    // Ctrl+P / Shift+Ctrl+P (or Alt+P): Cycle models forward / backward (when autocomplete is NOT visible).
    if !state.autocomplete.is_visible() {
        if ctrl && matches!(key.code, KeyCode::Char('p' | 'P')) {
            let backward = shift || key.code == KeyCode::Char('P');
            cycle_model(
                backward, config, factory, store, cwd, session_id, state, runtime,
            )
            .await;
            return Ok(false);
        }
        if alt && key.code == KeyCode::Char('p') {
            cycle_model(
                true, config, factory, store, cwd, session_id, state, runtime,
            )
            .await;
            return Ok(false);
        }
    }

    // Ctrl+O: Toggle startup help details (when empty) OR toggle tool output expansion!
    if ctrl && key.code == KeyCode::Char('o') {
        if state.items.is_empty() && !state.quiet_startup {
            state.show_startup_details = !state.show_startup_details;
        } else {
            state.expand_tools = !state.expand_tools;
            state.set_notice(if state.expand_tools {
                "Tool output: expanded"
            } else {
                "Tool output: collapsed"
            });
        }
        return Ok(false);
    }

    // Ctrl+T: Toggle thinking block visibility!
    if ctrl && key.code == KeyCode::Char('t') {
        state.hide_thinking = !state.hide_thinking;
        state.set_notice(if state.hide_thinking {
            "Thinking blocks: hidden"
        } else {
            "Thinking blocks: shown"
        });
        return Ok(false);
    }

    // Ctrl+V / Alt+V: attach the clipboard image to the draft, inserting its saved path.
    // Text paste arrives as a bracketed paste event, not this key.
    if (ctrl || alt) && !shift && matches!(key.code, KeyCode::Char('v' | 'V')) {
        paste_clipboard_image(state).await;
        state.refresh_autocomplete(cwd, store);
        return Ok(false);
    }

    // Ctrl+X: Copy last assistant message to clipboard!
    if ctrl && key.code == KeyCode::Char('x') {
        copy_last_assistant_message(state);
        return Ok(false);
    }

    // Alt+Up: Restore queued steering/follow-up messages back to editor!
    if alt && key.code == KeyCode::Up {
        let native_cleared = runtime
            .driver
            .clear_queued_messages()
            .await
            .unwrap_or_default();
        if restore_queued_to_editor(state, native_cleared) {
            state.refresh_autocomplete(cwd, store);
        }
        return Ok(false);
    }

    // 5. Inline fzf autocomplete menu navigation when visible below the editor.
    if state.autocomplete.is_visible() {
        let max_vis = state.autocomplete_max_items;
        match key.code {
            KeyCode::Up => {
                state.autocomplete.move_up(max_vis);
                return Ok(false);
            }
            KeyCode::Down => {
                state.autocomplete.move_down(max_vis);
                return Ok(false);
            }
            KeyCode::Char('p') if ctrl => {
                state.autocomplete.move_up(max_vis);
                return Ok(false);
            }
            KeyCode::Char('n') if ctrl => {
                state.autocomplete.move_down(max_vis);
                return Ok(false);
            }
            KeyCode::Tab => {
                state.accept_autocomplete_completion(cwd, store);
                return Ok(false);
            }
            KeyCode::Enter if !shift && !alt => {
                let trigger = state.autocomplete.trigger.clone();
                let selected = state.autocomplete.selected_item().cloned();
                if let (Some(trig), Some(sel)) = (trigger, selected) {
                    match trig {
                        AutocompleteTrigger::AtFile { .. } => {
                            state.accept_autocomplete_completion(cwd, store);
                            return Ok(false);
                        }
                        AutocompleteTrigger::SlashCommand { .. } => {
                            let full_cmd = format!("/{}", sel.item.value);
                            let _ = state.editor.take_input();
                            state.autocomplete = AutocompleteState::default();
                            state.scroll_from_bottom = 0;
                            if let Some(cmd) = parse_slash_command(&full_cmd) {
                                return handle_slash_command(
                                    cmd, &full_cmd, config, factory, store, cwd, session_id, state,
                                    runtime,
                                )
                                .await;
                            }
                            return Ok(false);
                        }
                        AutocompleteTrigger::SlashArg { cmd_name, .. } => {
                            let full_cmd = format!("/{cmd_name} {}", sel.item.value);
                            let _ = state.editor.take_input();
                            state.autocomplete = AutocompleteState::default();
                            state.scroll_from_bottom = 0;
                            if let Some(cmd) = parse_slash_command(&full_cmd) {
                                return handle_slash_command(
                                    cmd, &full_cmd, config, factory, store, cwd, session_id, state,
                                    runtime,
                                )
                                .await;
                            }
                            return Ok(false);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // 6. Transcript scrolling & Pi Multiline Editor bindings.
    match key.code {
        KeyCode::PageUp => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(10);
        }
        KeyCode::PageDown => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(10);
        }
        KeyCode::Home if ctrl => {
            state.scroll_from_bottom = u16::MAX / 2;
        }
        KeyCode::End if ctrl => {
            state.scroll_from_bottom = 0;
        }
        KeyCode::Up => {
            state.editor.move_up_or_history();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Down => {
            state.editor.move_down_or_history();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Left if ctrl || alt => {
            state.editor.move_word_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Right if ctrl || alt => {
            state.editor.move_word_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Left => {
            state.editor.move_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Right => {
            state.editor.move_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Home => {
            state.editor.move_line_start();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::End => {
            state.editor.move_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('a') if ctrl => {
            state.editor.move_line_start();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('e') if ctrl => {
            state.editor.move_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('b') if ctrl => {
            state.editor.move_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('f') if ctrl => {
            state.editor.move_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('b') if alt => {
            state.editor.move_word_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('f') if alt => {
            state.editor.move_word_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Backspace if alt => {
            state.editor.delete_word_back();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Backspace => {
            state.editor.backspace();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Delete | KeyCode::Char('d') if alt => {
            state.editor.delete_word_forward();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Delete => {
            state.editor.delete_forward();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('u') if ctrl => {
            state.editor.delete_to_line_start();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('k') if ctrl => {
            state.editor.delete_to_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('w') if ctrl => {
            state.editor.delete_word_back();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('y') if ctrl => {
            state.editor.yank();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('-' | '_') if ctrl => {
            state.editor.undo();
            state.refresh_autocomplete(cwd, store);
        }
        // Shift+Enter or Ctrl+J inserts a newline in the multiline editor (exact Pi behavior).
        KeyCode::Enter if shift => {
            state.editor.insert_newline();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('j') if ctrl => {
            state.editor.insert_newline();
            state.refresh_autocomplete(cwd, store);
        }
        // Alt+Enter queues a follow-up message when streaming, or submits when idle.
        KeyCode::Enter if alt => {
            let raw = state.editor.take_input();
            state.autocomplete = AutocompleteState::default();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            if state.streaming && state.draft_references_images(trimmed) {
                // Images can't ride a mid-turn steer or follow-up; keep the draft.
                state.editor.insert_str(&raw);
                state.set_notice("Images can be sent after the current turn finishes");
                return Ok(false);
            }
            let images = state.take_draft_images(trimmed);
            if state.streaming {
                queue_follow_up_message(trimmed, state, runtime).await;
            } else {
                state.scroll_from_bottom = 0;
                submit_prompt_with_images(
                    trimmed, trimmed, images, config, factory, cwd, store, session_id, state,
                    runtime,
                )
                .await;
            }
        }
        KeyCode::Enter => {
            let raw = state.editor.take_input();
            state.autocomplete = AutocompleteState::default();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            state.scroll_from_bottom = 0;
            if trimmed.starts_with('!') || parse_slash_command(trimmed).is_some() {
                state.clear_draft_images();
            }

            // Local bash execution (`!` or `!!`) matching Pi!
            if let Some(cmd_rest) = trimmed.strip_prefix("!!") {
                let shell_cmd = cmd_rest.trim();
                if !shell_cmd.is_empty() {
                    spawn_local_bash(shell_cmd, true, cwd, state, runtime);
                }
                return Ok(false);
            }
            if let Some(cmd_rest) = trimmed.strip_prefix('!') {
                let shell_cmd = cmd_rest.trim();
                if !shell_cmd.is_empty() {
                    spawn_local_bash(shell_cmd, false, cwd, state, runtime);
                }
                return Ok(false);
            }

            if let Some(cmd) = parse_slash_command(trimmed) {
                return handle_slash_command(
                    cmd, trimmed, config, factory, store, cwd, session_id, state, runtime,
                )
                .await;
            }

            if state.streaming && state.draft_references_images(trimmed) {
                // Images can't ride a mid-turn steer or follow-up; keep the draft.
                state.editor.insert_str(&raw);
                state.set_notice("Images can be sent after the current turn finishes");
                return Ok(false);
            }
            let images = state.take_draft_images(trimmed);
            if state.streaming {
                queue_steering_message(trimmed, state, runtime).await;
            } else {
                submit_prompt_with_images(
                    trimmed, trimmed, images, config, factory, cwd, store, session_id, state,
                    runtime,
                )
                .await;
            }
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            state.editor.insert_char(c);
            state.refresh_autocomplete(cwd, store);
        }
        _ => {}
    }

    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn handle_picker_key(
    key: KeyEvent,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> Result<bool> {
    state.clear_idle_selection();

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Inline session rename mode inside `/resume` (`Ctrl+R`).
    if let Some(picker) = state.picker.as_mut()
        && let Some((target_id, mut buf)) = picker.renaming.take()
    {
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Enter => {
                let new_title = buf.trim().to_owned();
                if !new_title.is_empty() {
                    if let Err(err) = store.rename_session(&target_id, &new_title) {
                        state.push_notice(
                            format!("Could not save session name: {err}"),
                            NoticeLevel::Error,
                        );
                        return Ok(false);
                    }
                    if target_id == *session_id {
                        runtime.title.reset(TitleSource::Manual);
                        state.session_name = Some(new_title.clone());
                        runtime.herdr.report_title(Some(&new_title));
                        emit_terminal_title(&new_title);
                        let _ = runtime.driver.set_session_name(&new_title).await;
                    }
                    state.cached_sessions = store.list_sessions(50).unwrap_or_default();
                    let cwd_str = cwd.to_string_lossy().into_owned();
                    let scope_filter = (!picker.scope_all).then_some(cwd_str.as_str());
                    let items = session_items(&state.cached_sessions, session_id, scope_filter);
                    picker.replace_items(items, Some(&target_id));
                }
            }
            KeyCode::Backspace => {
                buf.pop();
                picker.renaming = Some((target_id, buf));
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                buf.push(c);
                picker.renaming = Some((target_id, buf));
            }
            _ => {
                picker.renaming = Some((target_id, buf));
            }
        }
        return Ok(false);
    }

    let kind = state.picker.as_ref().map(|p| p.kind);

    match key.code {
        KeyCode::Esc => {
            state.picker = None;
            return Ok(false);
        }
        KeyCode::Char('c') if ctrl => {
            state.picker = None;
            return Ok(false);
        }
        KeyCode::Up => {
            if let Some(p) = state.picker.as_mut() {
                p.move_up();
            }
        }
        KeyCode::Down => {
            if let Some(p) = state.picker.as_mut() {
                p.move_down();
            }
        }
        KeyCode::Char('p') if ctrl => {
            if let Some(p) = state.picker.as_mut() {
                p.move_up();
            }
        }
        KeyCode::Char('n') if ctrl => {
            if let Some(p) = state.picker.as_mut() {
                p.move_down();
            }
        }
        KeyCode::PageUp => {
            if let Some(p) = state.picker.as_mut() {
                p.page_up();
            }
        }
        KeyCode::PageDown => {
            if let Some(p) = state.picker.as_mut() {
                p.page_down();
            }
        }
        KeyCode::Left => {
            if let Some(p) = state.picker.as_mut() {
                p.move_left();
            }
        }
        KeyCode::Right => {
            if let Some(p) = state.picker.as_mut() {
                p.move_right();
            }
        }
        KeyCode::Home => {
            if let Some(p) = state.picker.as_mut() {
                p.cursor = 0;
            }
        }
        KeyCode::End => {
            if let Some(p) = state.picker.as_mut() {
                p.cursor = p.query.len();
            }
        }
        KeyCode::Backspace => {
            if let Some(p) = state.picker.as_mut() {
                p.backspace();
            }
        }
        KeyCode::Delete => {
            if let Some(p) = state.picker.as_mut() {
                p.delete_forward();
            }
        }
        KeyCode::Char('u') if ctrl => {
            if let Some(p) = state.picker.as_mut() {
                p.clear_query();
            }
        }
        KeyCode::Char('w') if ctrl => {
            if let Some(p) = state.picker.as_mut() {
                p.delete_word_back();
            }
        }
        // `/resume`: Tab toggles Current Folder vs All sessions (exact Pi behavior!)
        KeyCode::Tab if kind == Some(PickerKind::Resume) => {
            if let Some(p) = state.picker.as_mut() {
                p.scope_all = !p.scope_all;
                p.title = if p.scope_all {
                    "Resume Session (All)".to_owned()
                } else {
                    "Resume Session (Current Folder)".to_owned()
                };
                let cwd_str = cwd.to_string_lossy().into_owned();
                let filter = (!p.scope_all).then_some(cwd_str.as_str());
                let items = session_items(&state.cached_sessions, session_id, filter);
                p.replace_items(items, None);
            }
        }
        // `/resume`: Ctrl+D deletes highlighted session
        KeyCode::Char('d') if ctrl && kind == Some(PickerKind::Resume) => {
            if let Some(p) = state.picker.as_mut()
                && let Some(sel) = p.selected_item().map(|f| f.item.value.clone())
                && sel != *session_id
            {
                let _ = store.delete_session(&sel);
                state.cached_sessions = store.list_sessions(50).unwrap_or_default();
                let cwd_str = cwd.to_string_lossy().into_owned();
                let filter = (!p.scope_all).then_some(cwd_str.as_str());
                let items = session_items(&state.cached_sessions, session_id, filter);
                p.replace_items(items, None);
            }
        }
        // `/resume`: Ctrl+R starts inline rename
        KeyCode::Char('r') if ctrl && kind == Some(PickerKind::Resume) => {
            if let Some(p) = state.picker.as_mut()
                && let Some(sel) = p.selected_item()
            {
                let id = sel.item.value.clone();
                let cur_label = sel.item.label.clone();
                p.renaming = Some((id, cur_label));
            }
        }
        // `/settings`: Space or Enter toggles/cycles setting live inside `/settings`!
        KeyCode::Char(' ') | KeyCode::Enter if kind == Some(PickerKind::Settings) => {
            let selected_key = state
                .picker
                .as_ref()
                .and_then(|p| p.selected_item())
                .map(|f| f.item.value.clone());
            if let Some(key_name) = selected_key {
                toggle_setting(&key_name, state, runtime).await;
                let updated = settings_items(SettingsSnapshot {
                    theme_name: &state.theme_name,
                    hide_thinking: state.hide_thinking,
                    expand_tools: state.expand_tools,
                    show_images: state.show_images,
                    image_protocol: state.image_protocol.label(),
                    quiet_startup: state.quiet_startup,
                    auto_compact: state.auto_compact,
                    editor_padding_x: state.editor_padding_x,
                    approval: state.approval,
                });
                if let Some(p) = state.picker.as_mut() {
                    p.replace_items(updated, Some(&key_name));
                }
            }
        }
        KeyCode::Enter => {
            if kind == Some(PickerKind::Mcp) {
                state.picker = None;
                return Ok(false);
            }
            let picked = state.picker.as_ref().and_then(|p| {
                p.selected_item()
                    .map(|sel| (p.kind, sel.item.value.clone()))
                    .or_else(|| {
                        let raw = p.query.trim();
                        if matches!(p.kind, PickerKind::Handoff | PickerKind::Provider)
                            && !raw.is_empty()
                        {
                            Some((p.kind, raw.to_owned()))
                        } else {
                            None
                        }
                    })
            });
            if let Some((picked_kind, value)) = picked {
                state.picker = None;
                let cmd = match picked_kind {
                    PickerKind::Model => SlashCommand::Model(Some(value)),
                    PickerKind::Thinking => SlashCommand::Thinking(Some(value)),
                    PickerKind::Provider => SlashCommand::SwitchProvider(Some(value)),
                    PickerKind::Handoff => SlashCommand::Handoff(Some(value)),
                    PickerKind::Resume => SlashCommand::Resume(Some(value)),
                    PickerKind::Theme => SlashCommand::Theme(Some(value)),
                    PickerKind::Settings | PickerKind::Mcp => return Ok(false),
                };
                let raw_picked = match &cmd {
                    SlashCommand::Model(Some(v)) => format!("/model {v}"),
                    SlashCommand::Thinking(Some(v)) => format!("/thinking {v}"),
                    SlashCommand::SwitchProvider(Some(v)) => format!("/provider {v}"),
                    SlashCommand::Handoff(Some(v)) => format!("/handoff {v}"),
                    SlashCommand::Resume(Some(v)) => format!("/resume {v}"),
                    SlashCommand::Theme(Some(v)) => format!("/theme {v}"),
                    _ => String::new(),
                };
                return handle_slash_command(
                    cmd, &raw_picked, config, factory, store, cwd, session_id, state, runtime,
                )
                .await;
            }
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            if let Some(p) = state.picker.as_mut() {
                p.insert_char(c);
            }
        }
        _ => {}
    }
    Ok(false)
}

async fn toggle_setting(key: &str, state: &mut AppState, runtime: &ActiveRuntime) {
    match key {
        "auto_compact" => state.auto_compact = !state.auto_compact,
        "hide_thinking" => state.hide_thinking = !state.hide_thinking,
        "expand_tools" => state.expand_tools = !state.expand_tools,
        "show_images" => state.show_images = !state.show_images,
        "quiet_startup" => state.quiet_startup = !state.quiet_startup,
        "editor_padding" => state.editor_padding_x = (state.editor_padding_x + 1) % 5,
        "approval" => {
            let next = match state.approval {
                ApprovalMode::Ask => ApprovalMode::AutoEdit,
                ApprovalMode::AutoEdit => ApprovalMode::Yolo,
                ApprovalMode::Yolo => ApprovalMode::Plan,
                ApprovalMode::Plan => ApprovalMode::Ask,
            };
            apply_approval_mode(next, state, runtime).await;
        }
        "theme" => {
            let mut names = vec!["dark".to_owned(), "light".to_owned()];
            for (n, _) in &state.resources.theme_entries {
                if !names.iter().any(|x| x.eq_ignore_ascii_case(n)) {
                    names.push(n.clone());
                }
            }
            let next_idx = names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(&state.theme_name))
                .map_or(0, |i| (i + 1) % names.len());
            let next_name = names[next_idx].clone();
            let _ = apply_theme_by_name(state, &runtime.pi_compat, &next_name);
        }
        _ => {}
    }
}

async fn apply_approval_mode(mode: ApprovalMode, state: &mut AppState, runtime: &ActiveRuntime) {
    match runtime.driver.set_approval_mode(mode).await {
        Ok(()) => {
            state.approval = mode;
            runtime.herdr.report_approval(mode);
            let timing = if runtime.driver_kind == Some(DriverKind::CodexAppServer)
                || runtime.driver_kind.is_none()
            {
                " (Codex sandbox changes apply next turn)"
            } else {
                ""
            };
            state.set_notice(format!("Tool approval: {mode}{timing}"));
        }
        Err(err) => state.push_notice(
            format!("Tool approval unchanged: {err}"),
            NoticeLevel::Error,
        ),
    }
}

async fn cycle_thinking_level(state: &mut AppState, runtime: &ActiveRuntime) {
    let next = state
        .thinking_level
        .next_in(&state.available_thinking_levels);
    if state.provider_exited {
        state.thinking_level = next;
        state.set_notice(format!(
            "Thinking level: {} (will apply on reconnect)",
            next.as_str()
        ));
        return;
    }
    match runtime.driver.set_thinking_level(next).await {
        Ok(()) => {
            state.thinking_level = next;
            state.set_notice(format!("Thinking level: {}", next.as_str()));
        }
        Err(CoreError::ProcessExited { .. }) => {
            state.provider_exited = true;
            state.thinking_level = next;
            state.set_notice(format!(
                "Thinking level: {} (will apply on reconnect)",
                next.as_str()
            ));
        }
        Err(err) => {
            state.push_notice(format!("Thinking level failed: {err}"), NoticeLevel::Error);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn cycle_model(
    backward: bool,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    if !state.models_loaded || state.cached_models.is_empty() {
        let mut fetched = if state.provider_exited {
            Vec::new()
        } else {
            runtime.driver.list_models().await.unwrap_or_default()
        };
        if fetched.is_empty()
            && let Some(cached) = state.provider_models.get(&state.provider)
        {
            fetched.clone_from(cached);
        }
        state.cached_models = fetched;
        state.models_loaded = true;
    }
    let (provider, active) = active_concrete_target(state);
    let models: Vec<_> = state.cached_models.iter().filter(|m| {
        !hux_core::model_visibility::hidden(&state.hidden_models, provider.as_deref().unwrap_or_default(), &m.id)
    }).collect();
    let current = active.as_deref().and_then(|cur| {
        models.iter().position(|m| m.id == cur || m.id.ends_with(&format!("/{cur}")))
    });
    let len = models.len();
    if len == 0 || (len == 1 && current.is_some()) {
        state.set_notice("No other visible model for this provider");
        return;
    }
    let next_idx = if backward {
        (current.unwrap_or(0) + len - 1) % len
    } else {
        current.map_or(0, |idx| (idx + 1) % len)
    };
    let next_id = models[next_idx].id.clone();
    if state.provider_exited && state.provider != "auto" {
        let target = format!("{}:{next_id}", state.provider);
        if let Err(err) = switch_provider(
            config, factory, store, cwd, session_id, state, runtime, &target, true, "handoff",
        )
        .await
        {
            state.push_notice(format!("Model switch failed: {err}"), NoticeLevel::Error);
        }
        return;
    }
    set_model_in_place(
        &next_id, config, factory, store, cwd, session_id, state, runtime,
    )
    .await;
}

fn spawn_local_bash(
    command: &str,
    excluded: bool,
    cwd: &Path,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    if state.running_bash {
        state.set_notice("A bash command is already running (press Esc to abort)");
        return;
    }
    let cmd_str = command.to_owned();
    let workdir = cwd.to_path_buf();
    let (res_tx, res_rx) = oneshot::channel();
    let (abort_tx, abort_rx) = oneshot::channel::<()>();
    runtime.bash_rx = Some(res_rx);
    runtime.bash_abort_tx = Some(abort_tx);
    state.running_bash = true;

    tokio::spawn(async move {
        let mut child = match tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd_str)
            .current_dir(&workdir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                let _ = res_tx.send(BashRunResult {
                    command: cmd_str,
                    output: format!("Failed to spawn shell: {err}"),
                    exit_code: Some(127),
                    excluded,
                });
                return;
            }
        };

        let out_handle = child.stdout.take();
        let err_handle = child.stderr.take();
        let wait_fut = async move {
            use tokio::io::AsyncReadExt;
            let mut stdout_buf = Vec::new();
            let mut stderr_buf = Vec::new();
            if let Some(mut o) = out_handle {
                let _ = o.read_to_end(&mut stdout_buf).await;
            }
            if let Some(mut e) = err_handle {
                let _ = e.read_to_end(&mut stderr_buf).await;
            }
            let status = child.wait().await.ok();
            let mut combined = String::from_utf8_lossy(&stdout_buf).into_owned();
            let err_str = String::from_utf8_lossy(&stderr_buf);
            if !err_str.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err_str);
            }
            (combined, status.and_then(|s| s.code()))
        };

        tokio::select! {
            (combined, code) = wait_fut => {
                let _ = res_tx.send(BashRunResult {
                    command: cmd_str,
                    output: combined,
                    exit_code: code,
                    excluded,
                });
            }
            _ = abort_rx => {
                let _ = res_tx.send(BashRunResult {
                    command: cmd_str,
                    output: "[cancelled]".to_owned(),
                    exit_code: Some(130),
                    excluded,
                });
            }
        }
    });
}

async fn queue_steering_message(msg: &str, state: &mut AppState, runtime: &ActiveRuntime) {
    if runtime.driver.steer(msg).await.is_ok() {
        state.queued_steering.push(msg.to_owned());
    } else {
        // Driver doesn't support mid-turn steer natively: queue as follow-up so message isn't lost.
        state.queued_followups.push(QueuedFollowUp::Text(msg.to_owned()));
        state.set_notice("Queued follow-up (press Esc to abort current turn)");
    }
}

async fn queue_follow_up_message(msg: &str, state: &mut AppState, runtime: &ActiveRuntime) {
    // Behind a locally queued image prompt, a provider-native follow-up would run first:
    // keep the order by queueing locally too.
    let behind_images = state.queued_followups.iter().any(QueuedFollowUp::has_images);
    if !behind_images && runtime.driver.follow_up(msg).await.is_ok() {
        state.set_notice("Queued follow-up on provider");
    } else {
        state.queued_followups.push(QueuedFollowUp::Text(msg.to_owned()));
    }
}

/// Move queued text (steering and follow-ups) back into the editor. Image follow-ups cannot
/// be edited as text: they stay queued, in order, and are sent once the provider is idle.
fn restore_queued_to_editor(state: &mut AppState, mut native_cleared: Vec<String>) -> bool {
    let has_text_followups = state
        .queued_followups
        .iter()
        .any(|f| matches!(f, QueuedFollowUp::Text(_)));
    if native_cleared.is_empty() && state.queued_steering.is_empty() && !has_text_followups {
        return false;
    }
    let mut restored = Vec::new();
    if native_cleared.is_empty() {
        restored.append(&mut state.queued_steering);
    } else {
        // Provider-returned clear_queue is authoritative for native steering + follow-up items.
        state.queued_steering.clear();
        restored.append(&mut native_cleared);
    }
    let mut kept = Vec::new();
    for followup in state.queued_followups.drain(..) {
        match followup {
            QueuedFollowUp::Text(text) => restored.push(text),
            images @ QueuedFollowUp::Images(_) => kept.push(images),
        }
    }
    state.queued_followups = kept;
    if !state.editor.is_empty() {
        restored.push(state.editor.text.clone());
    }
    state.editor.set_text(restored.join("\n"));
    true
}

fn copy_last_assistant_message(state: &mut AppState) {
    let Some(text) = state.last_assistant_text().map(str::to_owned) else {
        state.set_notice("No assistant message to copy");
        return;
    };
    if write_system_clipboard(&text) {
        state.set_notice("Copied last assistant message to clipboard");
    } else {
        state.set_notice("Clipboard tool unavailable (install wl-copy or xclip)");
    }
}

fn copy_session_id(state: &mut AppState) {
    if state.session_id.is_empty() {
        state.set_notice("No session ID yet");
        return;
    }
    let uri = hux_session_uri(&state.session_id);
    if write_system_clipboard(&uri) {
        state.set_notice(format!("Copied {uri}"));
    } else {
        state.set_notice("Clipboard tool unavailable (install wl-copy or xclip)");
    }
}

/// `hux://HOST/session/ID`, so a pasted reference names the tool and machine.
fn hux_session_uri(session_id: &str) -> String {
    let host = ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "localhost".to_owned());
    format!("hux://{host}/session/{session_id}")
}

fn write_system_clipboard(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
        ("pbcopy", &[]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = std::process::Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}

fn emit_terminal_title(title: &str) {
    let sanitized: String = title.chars().filter(|c| !c.is_control()).collect();
    let mut stdout = io::stdout();
    let _ = write!(stdout, "\x1b]0;{sanitized}\x07");
    let _ = stdout.flush();
}

fn apply_session_title(
    title: &str,
    source: TitleSource,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
    store: &SessionStore,
    session_id: &str,
) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return false;
    }
    let saved = match source {
        TitleSource::None => return false,
        TitleSource::Manual => store.rename_session(session_id, trimmed).map(|()| true),
        TitleSource::Harness => store.set_harness_title(session_id, trimmed),
        TitleSource::Autotitle | TitleSource::Fallback | TitleSource::Refined => {
            store.set_auto_title(session_id, trimmed, source == TitleSource::Refined)
        }
    };
    if !matches!(saved, Ok(true)) {
        return false;
    }
    if matches!(source, TitleSource::Manual | TitleSource::Harness) {
        runtime.title.reset(source);
    }
    state.session_name = Some(trimmed.to_owned());
    runtime.title.source = source;
    runtime.herdr.report_title(Some(trimmed));
    emit_terminal_title(trimmed);
    true
}

fn finish_autotitle(
    result: Option<(String, Option<String>)>,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
    store: &SessionStore,
    session_id: &str,
) {
    if result.as_ref().is_some_and(|(sid, _)| sid != session_id) {
        return;
    }
    runtime.title.rx = None;
    let source = match runtime.title.source {
        TitleSource::Fallback | TitleSource::Autotitle => TitleSource::Autotitle,
        TitleSource::Refined => TitleSource::Refined,
        _ => return,
    };
    if let Some((_, Some(title))) = result
        && apply_session_title(&title, source, state, runtime, store, session_id)
    {
        runtime.title.cancel_native_write();
        let driver = Arc::clone(&runtime.driver);
        runtime.title.native_write = Some(tokio::spawn(async move {
            let _ = driver.set_session_name(&title).await;
        }));
    }
    if let Some(context) = runtime.title.pending_refinement.take() {
        start_refinement(context, state, runtime, store, session_id);
    }
}

fn consider_refinement(
    state: &AppState,
    runtime: &mut ActiveRuntime,
    store: &SessionStore,
    session_id: &str,
) {
    let title = &mut runtime.title;
    if !title.config.is_llm_configured()
        || title.generator.is_none()
        || title.refinable
        || !matches!(title.source, TitleSource::Fallback | TitleSource::Autotitle)
        || title.pending_refinement.is_some()
    {
        return;
    }
    title.replies += 1;
    let Some(opening) = state.items.iter().find_map(|item| match item {
        TranscriptItem::User { text } | TranscriptItem::AgentMessage { text, .. }
            if !is_trivial_greeting(text) =>
        {
            Some(text.trim())
        }
        _ => None,
    }) else {
        return;
    };
    // A screenshot can be the only user turn. Wait for its interpretation, not another prompt.
    if title.replies < 2
        && !opening
            .split_whitespace()
            .any(hux_drivers::autotitle::is_attachment_path)
    {
        return;
    }
    // Keep the opening and reserve separate budgets for recent visible conversation.
    // Tool calls may split an assistant reply into several items. Never send thinking or tools.
    let mut context = format!("User: {}", opening.chars().take(480).collect::<String>());
    let recent: Vec<_> = state
        .items
        .iter()
        .rev()
        .filter_map(|item| match item {
            TranscriptItem::User { text } | TranscriptItem::AgentMessage { text, .. }
                if text.trim() != opening =>
            {
                Some(("User", text.trim()))
            }
            TranscriptItem::Assistant { text, .. } if !text.trim().is_empty() => {
                Some(("Assistant", text.trim()))
            }
            _ => None,
        })
        .take(4)
        .collect();
    for (role, text) in recent.into_iter().rev() {
        context.push('\n');
        context.push_str(role);
        context.push_str(": ");
        context.extend(text.chars().take(640));
    }
    if title.rx.is_some() {
        title.pending_refinement = Some(context);
    } else {
        start_refinement(context, state, runtime, store, session_id);
    }
}

fn start_refinement(
    context: String,
    state: &AppState,
    runtime: &mut ActiveRuntime,
    store: &SessionStore,
    session_id: &str,
) {
    if store.claim_title_refinement(session_id).unwrap_or(false) {
        runtime.title.source = TitleSource::Refined;
        spawn_autotitle_task(&context, &state.cwd, session_id, state, runtime);
    }
}

fn spawn_autotitle_task(
    prompt: &str,
    cwd: &Path,
    session_id: &str,
    state: &AppState,
    runtime: &mut ActiveRuntime,
) -> bool {
    let Some((cfg, factory)) = runtime.title.generator.clone() else {
        return false;
    };
    if !cfg.autotitle.is_llm_configured() {
        return false;
    }
    let active_provider = resolve_concrete_provider(&state.provider, state.model.as_deref())
        .unwrap_or_else(|| state.provider.clone());
    let cwd = cwd.to_path_buf();
    let sid = session_id.to_owned();
    let user_msg = prompt.to_owned();
    let refining = runtime.title.source == TitleSource::Refined;
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let res = if refining {
            hux_drivers::autotitle::refine_title(
                &cfg,
                &factory,
                &cwd,
                &active_provider,
                &user_msg,
            )
            .await
        } else {
            generate_title(&cfg, &factory, &cwd, &active_provider, &user_msg).await
        };
        let _ = tx.send((sid, res.ok().flatten()));
    });
    runtime.title.rx = Some(rx);
    true
}

fn maybe_trigger_autotitle(
    display_text: &str,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    if !runtime.title.config.enabled {
        return;
    }
    let should_title = match runtime.title.source {
        TitleSource::None => true,
        TitleSource::Fallback | TitleSource::Autotitle => {
            runtime.title.refinable && !is_trivial_greeting(display_text)
        }
        TitleSource::Refined | TitleSource::Harness | TitleSource::Manual => false,
    };
    if !should_title {
        return;
    }
    runtime.title.refinable = is_trivial_greeting(display_text);
    runtime.title.replies = 0;

    if matches!(runtime.title.source, TitleSource::None | TitleSource::Fallback)
        && let Some(fallback) =
            fallback_title_from_prompt(display_text, runtime.title.config.effective_max_chars())
    {
        apply_session_title(
            &fallback,
            TitleSource::Fallback,
            state,
            runtime,
            store,
            session_id,
        );
    }

    let _ = spawn_autotitle_task(display_text, cwd, session_id, state, runtime);
}

#[allow(clippy::too_many_arguments)]
async fn submit_prompt_text(
    display_text: &str,
    raw_prompt: &str,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    submit_prompt_with_images(
        display_text,
        raw_prompt,
        Vec::new(),
        config,
        factory,
        cwd,
        store,
        session_id,
        state,
        runtime,
    )
    .await;
}

/// Read the clipboard image and insert its marker (saved path) at the cursor.
async fn paste_clipboard_image(state: &mut AppState) {
    match clipboard::read_clipboard_image().await {
        Ok(pasted) => {
            let marker = state.attach_draft_image(pasted.attachment);
            let needs_space = state.editor.text[..state.editor.cursor]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace());
            if needs_space {
                state.editor.insert_char(' ');
            }
            state.editor.insert_str(&format!("{marker} "));
            state.set_notice(format!(
                "Attached {marker} ({}×{})",
                pasted.width, pasted.height
            ));
        }
        Err(msg) => state.set_notice(msg),
    }
}

#[allow(clippy::too_many_arguments)]
async fn submit_prompt_with_images(
    display_text: &str,
    raw_prompt: &str,
    images: Vec<ImageAttachment>,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    submit_prompt_with_named_images(
        display_text,
        raw_prompt,
        images,
        Vec::new(),
        true,
        config,
        factory,
        cwd,
        store,
        session_id,
        state,
        runtime,
    )
    .await;
}

/// [`submit_prompt_with_images`] with client display names for the images.
#[allow(clippy::too_many_arguments)]
async fn submit_prompt_with_named_images(
    display_text: &str,
    raw_prompt: &str,
    images: Vec<ImageAttachment>,
    names: Vec<Option<String>>,
    send_inline: bool,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    if state.streaming {
        queue_steering_message(raw_prompt, state, runtime).await;
        return;
    }

    // Drain any buffered driver events first and catch an already-closed channel before dispatch.
    loop {
        match runtime.events_rx.try_recv() {
            Ok(evt) => {
                handle_runtime_event(evt, DialogOrigin::Driver, state, runtime, store, session_id);
            }
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                state.provider_exited = true;
                break;
            }
        }
    }

    if state.provider_exited
        && let Err(err) = reconnect_exited_provider(
            config, factory, store, cwd, session_id, state, runtime,
        )
        .await
    {
        let err_msg = format!(
            "Failed to reconnect to {}: {err} (use /model or /handoff to switch)",
            state.provider
        );
        runtime.herdr.report_state(
            HerdrAgentState::Blocked,
            Some(session_id),
            Some(&format_error_message(&err_msg)),
        );
        state.push_notice(err_msg, NoticeLevel::Error);
        return;
    }

    let mut prompt_body = expand_at_files(raw_prompt, cwd);
    let mut bridge_ctx: Option<String> = None;

    if let Some(ref b) = runtime.bridge {
        match b.before_prompt(&prompt_body).await {
            Ok(res) => {
                if res.handled {
                    return;
                }
                prompt_body = res.prompt;
                bridge_ctx = res.injected_context;
            }
            Err(err) => {
                tracing::debug!(%err, "pi-bridge before_prompt skipped");
            }
        }
    }

    let mut sections = Vec::new();
    if let Some(handoff) = runtime.pending_handoff.take() {
        sections.push(handoff);
    }
    if !state.pending_bash_context.is_empty() {
        for (cmd, out) in state.pending_bash_context.drain(..) {
            sections.push(format!("Ran `{cmd}`\n```\n{out}\n```"));
        }
    }
    if let Some(ctx) = bridge_ctx {
        sections.push(format!(
            "<pi_extension_context>\n{ctx}\n</pi_extension_context>"
        ));
    }
    sections.push(prompt_body);
    let effective = sections.join("\n\n");

    let driver = Arc::clone(&runtime.driver);
    let registration = driver.prompt_epoch();
    // Keel startup prompts already reference saved files. Keep their previews
    // without changing the prompt or sending the same images a second way.
    let attachments = if send_inline { images.clone() } else { Vec::new() };
    let shown_images = app::UserImages { images, names };
    // Synchronously register the pending dispatch before draining pre-existing events
    // so any prior background completion is processed before `state.streaming = true`
    // and no subsequent background completion can clear this requested turn's state.
    let dispatch_fut =
        driver.start_registered_prompt_with_images(effective, attachments, registration);
    while let Ok(evt) = runtime.events_rx.try_recv() {
        handle_runtime_event(evt, DialogOrigin::Driver, state, runtime, store, session_id);
    }

    let preview_images = (!shown_images.images.is_empty())
        .then(|| (shown_images.images.clone(), shown_images.names.clone()));
    state.items.push_with_images(
        TranscriptItem::User {
            text: display_text.to_owned(),
        },
        shown_images,
    );
    runtime.journal.begin(
        store,
        session_id,
        "user",
        &state.provider,
        state.model.as_deref(),
    );
    let mut preview = None;
    if runtime.journal.record_message(store, "user", display_text) {
        // Persisted only once the provider confirms this exact prompt was sent.
        preview = runtime.journal.turn_id().zip(preview_images).map(|(turn, (images, names))| {
            chat_previews::UserPreview {
                target: hux_core::store::previews::PreviewTarget::User {
                    session_id: session_id.to_owned(),
                    turn_id: turn.to_owned(),
                    content: display_text.to_owned(),
                },
                images,
                names,
            }
        });
    } else {
        let _ = store.append_message(
            session_id,
            "user",
            display_text,
            &state.provider,
            state.model.as_deref(),
        );
    }
    maybe_trigger_autotitle(display_text, cwd, store, session_id, state, runtime);

    state.background_turn = false;
    state.streaming = true;
    state.conversation_begin(Some(display_text));
    runtime.assistant_buf.clear();
    runtime.turn_blocked_by_error = false;
    state.rate_limit_blocked = false;
    runtime
        .herdr
        .report_state(HerdrAgentState::Working, Some(session_id), None);

    if let Some(ref b) = runtime.bridge {
        b.notify_event("agent_start", serde_json::json!({})).await;
    }

    let (tx, mut rx) = oneshot::channel();
    let previews = runtime.journal.previews.sender();
    tokio::spawn(async move {
        let res = dispatch_fut.await;
        if let (Some(preview), Ok(hux_core::driver::PromptDispatch::Sent)) = (preview, &res) {
            previews.sent(preview);
        }
        let _ = tx.send(res);
    });
    tokio::task::yield_now().await;
    match rx.try_recv() {
        Ok(Ok(hux_core::driver::PromptDispatch::Sent))
        | Err(oneshot::error::TryRecvError::Closed) => {}
        Ok(Ok(hux_core::driver::PromptDispatch::CancelledBeforeSend)) => {
            state.streaming = false;
            runtime.journal.finish(
                store,
                hux_core::TurnStatus::Cancelled,
                Some("cancelled_before_send"),
            );
            runtime
                .herdr
                .report_state(HerdrAgentState::Idle, Some(session_id), None);
        }
        Ok(Err(err)) => {
            handle_prompt_send_error(&err, store, session_id, state, runtime);
        }
        Err(oneshot::error::TryRecvError::Empty) => {
            runtime.prompt_rx = Some(rx);
        }
    }
}

/// End the open turn before the driver or session changes under it.
fn settle_journal_on_switch(store: &SessionStore, state: &AppState, runtime: &mut ActiveRuntime) {
    let status = if state.streaming {
        hux_core::TurnStatus::Interrupted
    } else {
        hux_core::TurnStatus::Completed
    };
    runtime
        .journal
        .finish(store, status, Some("session_switch"));
}

/// Surface a failed transcript write once, without stopping the turn.
fn report_journal_error(state: &mut AppState, runtime: &mut ActiveRuntime) {
    if let Some(err) = runtime.journal.error.take() {
        state.push_notice(
            format!("Could not save transcript progress: {err}"),
            NoticeLevel::Warning,
        );
    }
}

fn handle_prompt_send_error(
    err: &hux_core::CoreError,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    state.streaming = false;
    if matches!(err, CoreError::ProcessExited { .. }) {
        state.provider_exited = true;
    }
    runtime
        .journal
        .finish(store, hux_core::TurnStatus::Failed, Some("send_failed"));
    let err_msg = format!("Failed to send prompt: {err}");
    runtime.herdr.report_state(
        HerdrAgentState::Blocked,
        Some(session_id),
        Some(&format_error_message(&err_msg)),
    );
    state.push_notice(err_msg, NoticeLevel::Error);
}

#[allow(clippy::too_many_arguments)]
async fn drain_queued_turns(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    loop {
        if state.streaming || state.running_bash || state.is_blocked() || state.provider_exited {
            return;
        }
        if state.queued_followups.is_empty() {
            break;
        }
        match state.queued_followups.remove(0) {
            QueuedFollowUp::Text(next_msg) => {
                submit_prompt_text(
                    &next_msg, &next_msg, config, factory, cwd, store, session_id, state, runtime,
                )
                .await;
            }
            QueuedFollowUp::Images(queued) => {
                if !runtime.driver.supports_image_prompts() {
                    // The provider changed under the queue: never downgrade to text or send
                    // to a provider that drops images. Say so, keep the saved files, move on.
                    state.push_notice(
                        format!(
                            "Queued images were not sent: {} does not accept image prompts \
                             (saved: {})",
                            state.provider,
                            queued_image_paths(&queued)
                        ),
                        NoticeLevel::Error,
                    );
                    continue;
                }
                state.scroll_from_bottom = 0;
                let paths = queued_image_paths(&queued);
                if let Err(err) = send_image_prompt(
                    queued, config, factory, cwd, store, session_id, state, runtime,
                )
                .await
                {
                    // A synchronous refusal produces no later turn-end event.
                    // Report it, then continue to the next item if still idle.
                    let shown = state.items.iter().rev().take(4).any(|item| {
                        matches!(item, TranscriptItem::System { text, .. } if *text == err.detail)
                    });
                    if !shown {
                        state.push_notice(
                            format!("Queued images were not sent: {} (saved: {paths})", err.detail),
                            NoticeLevel::Error,
                        );
                    }
                }
            }
        }
    }
    if !state.queued_agent_messages.is_empty() {
        let next = state.queued_agent_messages.remove(0);
        submit_agent_message(next.from, next.body, cwd, store, session_id, state, runtime).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_agent_message(
    req: AgentDeliverRequest,
    pane_id: &str,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> std::result::Result<AgentDeliverResult, String> {
    if state.provider_exited {
        return Err("provider process has exited".to_owned());
    }
    let body = req.body.trim_end_matches('\n').to_owned();
    if body.trim().is_empty() {
        return Err("agent message body must be non-empty".to_owned());
    }

    // Blocked (approval modal, interactive dialog, or rate-limit wait): never corrupt the modal;
    // enqueue cleanly to run once the block clears.
    if state.is_blocked() {
        state.queued_agent_messages.push(QueuedAgentMessage {
            from: req.from,
            body,
        });
        return Ok(AgentDeliverResult {
            pane_id: pane_id.to_owned(),
            session_id: session_id.to_owned(),
            delivery: DeliveryOutcome::Queued,
        });
    }

    // Working (turn actively streaming): steer if driver supports it and mode != Queue,
    // otherwise enqueue cleanly in the pending agent message queue.
    if state.streaming {
        let wrapped = format_pane_message(&req.from, &body);
        if req.mode != DeliveryMode::Queue && runtime.driver.steer(&wrapped).await.is_ok() {
            let sender_label = req.from.badge_label();
            state.items.push(TranscriptItem::AgentMessage {
                from: req.from,
                text: body,
            });
            if !runtime
                .journal
                .record_message(store, "agent_message", &wrapped)
            {
                let _ = store.append_message(
                    session_id,
                    "agent_message",
                    &wrapped,
                    &state.provider,
                    state.model.as_deref(),
                );
            }
            state.set_notice(format!("Steered by agent message from {sender_label}"));
            return Ok(AgentDeliverResult {
                pane_id: pane_id.to_owned(),
                session_id: session_id.to_owned(),
                delivery: DeliveryOutcome::Steered,
            });
        }
        state.queued_agent_messages.push(QueuedAgentMessage {
            from: req.from,
            body,
        });
        return Ok(AgentDeliverResult {
            pane_id: pane_id.to_owned(),
            session_id: session_id.to_owned(),
            delivery: DeliveryOutcome::Queued,
        });
    }

    // Idle: start a new turn immediately.
    submit_agent_message(req.from, body, cwd, store, session_id, state, runtime).await;
    Ok(AgentDeliverResult {
        pane_id: pane_id.to_owned(),
        session_id: session_id.to_owned(),
        delivery: DeliveryOutcome::Started,
    })
}

#[allow(clippy::too_many_arguments)]
async fn submit_agent_message(
    from: AgentMessageSender,
    body: String,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    let wrapped = format_pane_message(&from, &body);
    let mut prompt_body = wrapped.clone();
    let mut bridge_ctx: Option<String> = None;

    if let Some(ref b) = runtime.bridge {
        match b.before_prompt(&prompt_body).await {
            Ok(res) => {
                if res.handled {
                    return;
                }
                prompt_body = res.prompt;
                bridge_ctx = res.injected_context;
            }
            Err(err) => {
                tracing::debug!(%err, "pi-bridge before_prompt skipped for agent message");
            }
        }
    }

    let mut sections = Vec::new();
    if let Some(handoff) = runtime.pending_handoff.take() {
        sections.push(handoff);
    }
    if !state.pending_bash_context.is_empty() {
        for (cmd, out) in state.pending_bash_context.drain(..) {
            sections.push(format!("Ran `{cmd}`\n```\n{out}\n```"));
        }
    }
    if let Some(ctx) = bridge_ctx {
        sections.push(format!(
            "<pi_extension_context>\n{ctx}\n</pi_extension_context>"
        ));
    }
    sections.push(prompt_body);
    let effective = sections.join("\n\n");

    let driver = Arc::clone(&runtime.driver);
    let registration = driver.prompt_epoch();
    let dispatch_fut = driver.start_registered_prompt(effective, registration);
    while let Ok(evt) = runtime.events_rx.try_recv() {
        handle_runtime_event(evt, DialogOrigin::Driver, state, runtime, store, session_id);
    }

    maybe_trigger_autotitle(&body, cwd, store, session_id, state, runtime);
    state.items.push(TranscriptItem::AgentMessage {
        from,
        text: body.clone(),
    });
    runtime
        .journal
        .begin(store, session_id, "agent", &state.provider, state.model.as_deref());
    if !runtime.journal.record_message(store, "agent_message", &wrapped) {
        let _ = store.append_message(
            session_id,
            "agent_message",
            &wrapped,
            &state.provider,
            state.model.as_deref(),
        );
    }

    state.background_turn = false;
    state.streaming = true;
    state.conversation_begin(Some(&body));
    state.scroll_from_bottom = 0;
    runtime.assistant_buf.clear();
    runtime.turn_blocked_by_error = false;
    state.rate_limit_blocked = false;
    runtime
        .herdr
        .report_state(HerdrAgentState::Working, Some(session_id), None);

    if let Some(ref b) = runtime.bridge {
        b.notify_event("agent_start", serde_json::json!({})).await;
    }

    let (tx, mut rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = tx.send(dispatch_fut.await);
    });
    tokio::task::yield_now().await;
    match rx.try_recv() {
        Ok(Ok(hux_core::driver::PromptDispatch::Sent))
        | Err(oneshot::error::TryRecvError::Closed) => {}
        Ok(Ok(hux_core::driver::PromptDispatch::CancelledBeforeSend)) => {
            state.streaming = false;
            runtime.journal.finish(
                store,
                hux_core::TurnStatus::Cancelled,
                Some("cancelled_before_send"),
            );
            runtime
                .herdr
                .report_state(HerdrAgentState::Idle, Some(session_id), None);
        }
        Ok(Err(err)) => {
            handle_prompt_send_error(&err, store, session_id, state, runtime);
        }
        Err(oneshot::error::TryRecvError::Empty) => {
            runtime.prompt_rx = Some(rx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_slash_command(
    cmd: SlashCommand,
    raw_input: &str,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> Result<bool> {
    match cmd {
        SlashCommand::Quit => return Ok(true),
        SlashCommand::Hotkeys => {
            state.items.push(TranscriptItem::HotkeysTable);
        }
        SlashCommand::Settings => {
            let items = settings_items(SettingsSnapshot {
                theme_name: &state.theme_name,
                hide_thinking: state.hide_thinking,
                expand_tools: state.expand_tools,
                show_images: state.show_images,
                image_protocol: state.image_protocol.label(),
                quiet_startup: state.quiet_startup,
                auto_compact: state.auto_compact,
                editor_padding_x: state.editor_padding_x,
                approval: state.approval,
            });
            state.picker = Some(PickerState::new(
                PickerKind::Settings,
                "Settings",
                None,
                items,
            ));
        }
        SlashCommand::Providers => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            let lines: Vec<String> = health
                .into_iter()
                .map(|h| {
                    let marker = if h.name == state.provider { "✓" } else { " " };
                    let status = if h.installed { "installed" } else { "missing" };
                    format!("{marker} {:10} {:18} [{status}]", h.name, h.driver)
                })
                .collect();
            state.push_notice(
                format!("Providers\n{}", lines.join("\n")),
                NoticeLevel::Info,
            );
        }
        SlashCommand::SwitchProvider(None) => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            seed_handoff_caches(config, store, state);
            let items = handoff_items(
                &health,
                &state.ranked_providers,
                &state.hidden_models,
                &state.provider_models,
                &state.provider,
                state.model.as_deref(),
                state.thinking_level,
            );
            state.picker = Some(PickerState::new(
                PickerKind::Provider,
                "Provider / Model",
                Some("Switch to a provider or provider:model (starts fresh session)".to_owned()),
                items,
            ));
        }
        SlashCommand::SwitchProvider(Some(target)) => {
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, false, "switch",
            )
            .await
            {
                state.push_notice(format!("Switch failed: {err}"), NoticeLevel::Error);
            }
        }
        SlashCommand::Handoff(None) => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            seed_handoff_caches(config, store, state);
            let items = handoff_items(
                &health,
                &state.ranked_providers,
                &state.hidden_models,
                &state.provider_models,
                &state.provider,
                state.model.as_deref(),
                state.thinking_level,
            );
            state.picker = Some(PickerState::new(
                PickerKind::Handoff,
                "Handoff to Provider / Model",
                Some(
                    "Transfer current conversation context to a provider or provider:model"
                        .to_owned(),
                ),
                items,
            ));
        }
        SlashCommand::Handoff(Some(target)) => {
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, true, "handoff",
            )
            .await
            {
                state.push_notice(format!("Handoff failed: {err}"), NoticeLevel::Error);
            }
        }
        SlashCommand::Fork(None) => {
            state.push_notice(
                "Usage: /fork [-p provider] [-m model] [--shared] [--split] [-t title] <prompt>",
                NoticeLevel::Info,
            );
        }
        SlashCommand::Fork(Some(raw)) => {
            match run_keel_fork_command(&raw, cwd).await {
                Ok(entry) => {
                    upsert_subagent(state, entry.clone());
                    state.items.push(TranscriptItem::Subagent(entry));
                    state.scroll_from_bottom = 0;
                }
                Err(err) => {
                    state.push_notice(format!("Fork subagent failed: {err}"), NoticeLevel::Error);
                }
            }
        }
        SlashCommand::Subagents => {
            match refresh_keel_subagents(state).await {
                Ok(list) => {
                    if list.is_empty() {
                        state.push_notice(
                            "No child subagents found for this pane. Spawn one with /fork <prompt>.",
                            NoticeLevel::Info,
                        );
                    } else {
                        let mut lines = vec![format!("Child subagents ({}):", list.len())];
                        for sub in &list {
                            let pm = match (sub.provider.as_deref(), sub.model.as_deref()) {
                                (Some(p), Some(m)) if !m.is_empty() => format!("{p}/{m}"),
                                (Some(p), _) => p.to_owned(),
                                _ => "hux".to_owned(),
                            };
                            let short = &sub.pane_id[sub.pane_id.len().saturating_sub(6)..];
                            lines.push(format!(
                                "  ↳ [{}] {} ({pm}) · pane:{short}",
                                sub.status, sub.title
                            ));
                        }
                        state.push_notice(lines.join("\n"), NoticeLevel::Info);
                    }
                }
                Err(err) => {
                    state.push_notice(
                        format!("Could not query subagents: {err}"),
                        NoticeLevel::Warning,
                    );
                }
            }
        }
        SlashCommand::Model(None) => {
            if !state.models_loaded || state.cached_models.is_empty() {
                let fetched = runtime.driver.list_models().await.unwrap_or_default();
                state.cached_models.clone_from(&fetched);
                state.models_loaded = true;
                let concrete = resolve_concrete_provider(&state.provider, state.model.as_deref());
                cache_discovered_models(concrete.as_deref(), &fetched, store, state);
                state.sync_context_window_from_models();
            }
            state.cached_providers = check_providers_health(config);
            seed_handoff_caches(config, store, state);
            spawn_catalog_discovery(config, factory, cwd, state, runtime);
            let items = model_picker_items(state);
            let pending = runtime.catalog.pending.len();
            if items.is_empty() && pending == 0 {
                state.push_notice(
                    format!(
                        "Active model: {} (no provider advertises a catalog; use /model <provider>:<id>)",
                        state.model.as_deref().unwrap_or("default")
                    ),
                    NoticeLevel::Muted,
                );
            } else {
                state.picker = Some(PickerState::new(
                    PickerKind::Model,
                    "Models",
                    Some(model_picker_subtitle(pending, &runtime.catalog.failed)),
                    items,
                ));
            }
        }
        SlashCommand::Model(Some(raw)) => {
            let (active_provider, active_model) = active_concrete_target(state);
            let (target_provider, model_id) = match split_provider_model(config, &raw) {
                Some((p, m)) => (Some(p.to_owned()), m.to_owned()),
                None => (active_provider.clone(), raw.clone()),
            };
            let same_provider = target_provider == active_provider;
            if !state.provider_exited
                && same_provider
                && active_model.as_deref() == Some(model_id.as_str())
            {
                state.set_notice(format!("Model: {model_id}"));
            } else if !state.provider_exited && same_provider && state.provider != "auto" {
                set_model_in_place(
                    &model_id, config, factory, store, cwd, session_id, state, runtime,
                )
                .await;
            } else if let Some(provider) = target_provider {
                // Another provider, leaving `auto`, or reconnecting after provider exit: hand off with context.
                let target = format!("{provider}:{model_id}");
                if let Err(err) = switch_provider(
                    config, factory, store, cwd, session_id, state, runtime, &target, true,
                    "handoff",
                )
                .await
                {
                    state.push_notice(format!("Model switch failed: {err}"), NoticeLevel::Error);
                }
            } else {
                set_model_in_place(
                    &model_id, config, factory, store, cwd, session_id, state, runtime,
                )
                .await;
            }
        }
        SlashCommand::Thinking(None) => {
            let items = thinking_items(&state.available_thinking_levels, state.thinking_level);
            state.picker = Some(PickerState::new(
                PickerKind::Thinking,
                "Thinking Level",
                Some("Shift+Tab cycles thinking levels in-session".to_owned()),
                items,
            ));
        }
        SlashCommand::Thinking(Some(raw)) => match raw.parse::<ThinkingLevel>() {
            Ok(level) if state.provider_exited => {
                state.thinking_level = level;
                state.set_notice(format!(
                    "Thinking level: {} (will apply on reconnect)",
                    level.as_str()
                ));
            }
            Ok(level) => match runtime.driver.set_thinking_level(level).await {
                Ok(()) => {
                    state.thinking_level = level;
                    state.set_notice(format!("Thinking level: {}", level.as_str()));
                }
                Err(CoreError::ProcessExited { .. }) => {
                    state.provider_exited = true;
                    state.thinking_level = level;
                    state.set_notice(format!(
                        "Thinking level: {} (will apply on reconnect)",
                        level.as_str()
                    ));
                }
                Err(err) => {
                    state.push_notice(format!("Thinking level failed: {err}"), NoticeLevel::Error);
                }
            },
            Err(err) => state.push_notice(err.to_string(), NoticeLevel::Error),
        },
        // Kept for backward compatibility if typed directly, without cluttering the Pi UI.
        SlashCommand::Approval(None) => {
            state.push_notice(
                format!(
                    "Harness tool policy: {} (change in /settings or via /approval <ask|auto-edit|yolo|plan>)",
                    state.approval
                ),
                NoticeLevel::Muted,
            );
        }
        SlashCommand::Approval(Some(raw)) => match raw.parse::<ApprovalMode>() {
            Ok(mode) => apply_approval_mode(mode, state, runtime).await,
            Err(err) => state.push_notice(err.to_string(), NoticeLevel::Error),
        },
        SlashCommand::Name(None) => {
            let cur = state.session_name.as_deref().unwrap_or("(unnamed)");
            state.push_notice(format!("Session name: {cur}"), NoticeLevel::Muted);
        }
        SlashCommand::Name(Some(new_name)) => {
            let trimmed = new_name.trim().to_owned();
            if trimmed == "--auto" {
                let seed = state
                    .items
                    .iter()
                    .find_map(|item| match item {
                        TranscriptItem::User { text } if !is_trivial_greeting(text) => {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                    .or_else(|| {
                        state.items.iter().find_map(|item| match item {
                            TranscriptItem::User { text } => Some(text.clone()),
                            _ => None,
                        })
                    });
                if let Some(prompt) = seed {
                    store.enable_autotitle(session_id)?;
                    runtime.title.reset(TitleSource::Fallback);
                    if spawn_autotitle_task(&prompt, cwd, session_id, state, runtime) {
                        state.set_notice("Regenerating session title...");
                    } else if let Some(fallback) = fallback_title_from_prompt(
                        &prompt,
                        runtime.title.config.effective_max_chars(),
                    ) {
                        apply_session_title(
                            &fallback,
                            TitleSource::Fallback,
                            state,
                            runtime,
                            store,
                            session_id,
                        );
                        state.set_notice(format!("Session renamed to '{fallback}'"));
                    }
                } else {
                    state.push_notice(
                        "Send a message first before auto-titling this session",
                        NoticeLevel::Warning,
                    );
                }
            } else if !trimmed.is_empty() {
                if apply_session_title(
                    &trimmed,
                    TitleSource::Manual,
                    state,
                    runtime,
                    store,
                    session_id,
                ) {
                    let _ = runtime.driver.set_session_name(&trimmed).await;
                    state.set_notice(format!("Session renamed to '{trimmed}'"));
                } else {
                    state.push_notice("Could not save session name", NoticeLevel::Error);
                }
            }
        }
        SlashCommand::SessionInfo => {
            let user_cnt = state
                .items
                .iter()
                .filter(|i| matches!(i, TranscriptItem::User { .. }))
                .count();
            let asst_cnt = state
                .items
                .iter()
                .filter(|i| matches!(i, TranscriptItem::Assistant { .. }))
                .count();
            let tool_cnt = state
                .items
                .iter()
                .filter(|i| matches!(i, TranscriptItem::Tool { .. }))
                .count();
            let tel = &state.telemetry;
            let total_tokens = tel.total_input + tel.total_output;
            let info = format!(
                "Session\n  ID: {} (/copy-id copies its hux:// URI)\n  Name: {}\n  Provider: {} ({})\n  Thinking: {}\n\nMessages\n  User: {user_cnt}\n  Assistant: {asst_cnt}\n  Tools: {tool_cnt} calls\n\nTokens\n  Input: {}\n  Output: {}\n  Cache Read: {}\n  Total: {}\n  Cost: ${:.4}",
                state.session_id,
                state.session_name.as_deref().unwrap_or("(unnamed)"),
                state.provider,
                state.model.as_deref().unwrap_or("default"),
                state.thinking_level.as_str(),
                format_token_count(tel.total_input),
                format_token_count(tel.total_output),
                format_token_count(tel.total_cache_read),
                format_token_count(total_tokens),
                tel.total_cost_usd,
            );
            state.push_notice(info, NoticeLevel::Muted);
        }
        SlashCommand::Compact(instructions) => {
            match runtime.driver.compact(instructions.as_deref()).await {
                Ok(Some(summary)) => state.push_notice(summary, NoticeLevel::Muted),
                Ok(None) => state.push_notice("Context compacted.", NoticeLevel::Muted),
                Err(_) => {
                    // Fallback cross-provider compaction: synthesize handoff summary and start fresh session on same provider!
                    let current = state.provider.clone();
                    if let Err(err) = switch_provider(
                        config, factory, store, cwd, session_id, state, runtime, &current, true,
                        "compact",
                    )
                    .await
                    {
                        state.push_notice(format!("Compact failed: {err}"), NoticeLevel::Error);
                    } else {
                        state.push_notice(
                            "Compacted transcript into a fresh session context.",
                            NoticeLevel::Muted,
                        );
                    }
                }
            }
        }
        SlashCommand::Conversation(arg) => match arg.as_deref().map(str::trim) {
            Some("off") => {
                state.conversation = None;
                state.scroll_from_bottom = 0;
                state.set_notice("Conversation mode off");
            }
            None if state.conversation.is_some() => {
                state.conversation = None;
                state.scroll_from_bottom = 0;
                state.set_notice("Conversation mode off");
            }
            Some("status") => {
                let text = state.conversation.as_deref().map_or_else(
                    || "Conversation mode is off".to_owned(),
                    |c| {
                        let label = hux_core::format_provider_target_label(
                            &c.presenter.provider,
                            c.presenter.model.as_deref(),
                            c.presenter.effort.as_deref(),
                        );
                        match c.last_failure() {
                            Some(why) => format!("Conversation mode is on · {label} · last failure: {why}"),
                            None => format!("Conversation mode is on · {label}"),
                        }
                    },
                );
                state.set_notice(text);
            }
            None | Some("on") => {
                set_conversation(config, &config.conversation.presenter, state);
            }
            Some(presenter) => set_conversation(config, presenter, state),
        },
        SlashCommand::Details => {
            let notice = match state.conversation.as_deref_mut() {
                Some(c) => {
                    c.show_full = !c.show_full;
                    if c.show_full {
                        "Full record · /details returns to the conversation"
                    } else {
                        "Conversation"
                    }
                }
                None => "Already showing the full record",
            };
            state.scroll_from_bottom = 0;
            state.set_notice(notice);
        }
        SlashCommand::Copy => {
            copy_last_assistant_message(state);
        }
        SlashCommand::CopyId => {
            copy_session_id(state);
        }
        SlashCommand::Resume(None) => {
            let list = store.list_sessions(50).unwrap_or_default();
            state.cached_sessions = list;
            let cwd_str = cwd.to_string_lossy().into_owned();
            let items = session_items(&state.cached_sessions, session_id, Some(&cwd_str));
            state.picker = Some(PickerState::new(
                PickerKind::Resume,
                "Resume Session (Current Folder)",
                None,
                items,
            ));
        }
        SlashCommand::Resume(Some(id_prefix)) => match store.get_session(&id_prefix)? {
            Some(rec) => {
                let mut start_opts = SessionStartOptions::new(
                    rec.provider.clone(),
                    cwd.to_path_buf(),
                    state.approval,
                    rec.model.clone(),
                    rec.native_session_id.clone(),
                );
                start_opts.thinking_level = Some(state.thinking_level);
                start_opts.emit_unsolicited_events = true;
                if rec.provider == "auto" {
                    start_opts.resume_transcript =
                        Some(store.build_handoff_context(&rec.id, 16_000)?);
                }
                let StartedSession {
                    driver: new_driver,
                    events: new_rx,
                    bridge: new_bridge,
                    bridge_events: new_bridge_rx,
                    kind,
                } = start_selected(config, factory, &runtime.pi_compat, start_opts).await?;
                if let Some(ref b) = runtime.bridge {
                    b.shutdown().await;
                }
                let _ = runtime.driver.close().await;
                settle_journal_on_switch(store, state, runtime);
                let new_commands = new_driver.list_commands().await.unwrap_or_default();
                if let Some(ref b) = new_bridge {
                    b.notify_event("session_start", serde_json::json!({})).await;
                }
                session_id.clone_from(&rec.id);
                state.session_id.clone_from(&rec.id);
                runtime.assistant_buf.clear();
                state.provider.clone_from(&rec.provider);
                state.model = new_driver.current_model().or(rec.model);
                if let Some(lvl) = new_driver.current_thinking_level() {
                    state.thinking_level = lvl;
                }
                state.items.clear();
                state.telemetry.reset();
                clear_monitors(state, &runtime.herdr);
                state.status_badges.clear();
                state.above_widgets.clear();
                state.below_widgets.clear();
                state.pending_dialog = None;
                state.rate_limit_blocked = false;
                let restored = journal::restore_with_previews(store, &rec.id)?;
                let interrupted = restored.settled;
                state.items.extend_restored(restored.items, restored.images);
                state.cached_models.clear();
                state.models_loaded = false;
                runtime.models_rx = Some(spawn_model_prefetch(Arc::clone(&new_driver)));
                runtime.thinking_levels_rx = Some(spawn_thinking_prefetch(Arc::clone(&new_driver)));
                runtime.prompt_rx = None;
                runtime.driver = new_driver;
                runtime.events_rx = new_rx;
                state.provider_exited = false;
                runtime.bridge = new_bridge;
                runtime.bridge_rx = new_bridge_rx;
                runtime.provider_commands = new_commands;
                runtime.driver_kind = kind;
                runtime.pending_handoff = if interrupted > 0 {
                    Some(journal::interrupted_prompt_note())
                } else {
                    None
                };
                runtime.turn_blocked_by_error = false;
                state.streaming = false;
                state.pending_approval = None;
                sync_pi_resources(
                    state,
                    &runtime.pi_compat,
                    runtime.bridge.as_ref(),
                    &runtime.provider_commands,
                );
                if let Some(ref inbox_srv) = runtime.inbox {
                    runtime.herdr.report_inbox(
                        session_id,
                        inbox_srv.socket_path(),
                        state.approval,
                        Some("resume"),
                    );
                } else {
                    runtime.herdr.report_session(session_id, Some("resume"));
                }
                runtime.herdr.report_metadata_with_approval(
                    &state.provider,
                    state.model.as_deref(),
                    state.approval,
                );
                runtime.title.restore(store, state)?;
                if let Some(ref title) = state.session_name {
                    emit_terminal_title(title);
                }
                runtime.herdr.report_title(state.session_name.as_deref());
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Idle, Some(session_id), None);
                state.set_notice(format!(
                    "Resumed session {}",
                    &rec.id[..8.min(rec.id.len())]
                ));
            }
            None => state.push_notice(
                format!("Session not found: {id_prefix}"),
                NoticeLevel::Error,
            ),
        },
        SlashCommand::Theme(None) => {
            let items = theme_items(&state.resources.theme_entries, &state.theme_name);
            state.picker = Some(PickerState::new(
                PickerKind::Theme,
                "Select Theme",
                Some(format!("Active: {}", state.theme_name)),
                items,
            ));
        }
        SlashCommand::Theme(Some(requested)) => {
            if apply_theme_by_name(state, &runtime.pi_compat, &requested) {
                state.set_notice(format!("Theme: {}", state.theme_name));
            } else {
                state.push_notice(
                    format!("Theme '{requested}' not found. Run /theme to select."),
                    NoticeLevel::Error,
                );
            }
        }
        SlashCommand::Mcp => {
            let mut items: Vec<MenuItem> = Vec::new();
            if runtime.driver_kind == Some(DriverKind::PiRpc) {
                items.push(MenuItem {
                    value: "native-pi".to_owned(),
                    label: "Native Pi Runtime".to_owned(),
                    badge: Some("[native]".to_owned()),
                    description: Some("~/.pi/agent extensions, skills & MCP loaded directly by pi".to_owned()),
                    detail: Some("Pi driver delegates MCP servers and extensions directly to the underlying pi process".to_owned()),
                    is_active: true,
                    extra_search: "pi native mcp".to_owned(),
                    accepts_arg: false,
                });
            } else {
                let skills_count = runtime.pi_compat.skills.len();
                items.push(MenuItem {
                    value: "skills-injection".to_owned(),
                    label: "Agent Skills Injection".to_owned(),
                    badge: Some(format!("[{skills_count} skills]")),
                    description: Some(format!("Injected into {} system context", state.provider)),
                    detail: Some(format!(
                        "Skills: {}",
                        if state.resources.skill_names.is_empty() {
                            "none".to_owned()
                        } else {
                            state.resources.skill_names.join(", ")
                        }
                    )),
                    is_active: skills_count > 0,
                    extra_search: "skills system prompt".to_owned(),
                    accepts_arg: false,
                });
                if let Some(ref b) = runtime.bridge {
                    let tools_desc = if b.tools.is_empty() {
                        "No extension tools registered".to_owned()
                    } else {
                        format!("{} bridged tool(s)", b.tools.len())
                    };
                    items.push(MenuItem {
                        value: "hux-pi-bridge".to_owned(),
                        label: "hux-pi-bridge".to_owned(),
                        badge: Some("[stdio MCP]".to_owned()),
                        description: Some(tools_desc),
                        detail: Some(format!("Tools: {}", b.tools.join(", "))),
                        is_active: !b.tools.is_empty(),
                        extra_search: b.tools.join(" "),
                        accepts_arg: false,
                    });
                } else {
                    items.push(MenuItem {
                        value: "no-bridge".to_owned(),
                        label: "Pi TS Extension MCP Bridge".to_owned(),
                        badge: Some("[inactive]".to_owned()),
                        description: Some(
                            "No portable TS extension tools active for this harness".to_owned(),
                        ),
                        detail: Some(
                            "Configure [pi_compat] in ~/.config/hux/config.toml".to_owned(),
                        ),
                        is_active: false,
                        extra_search: "bridge inactive".to_owned(),
                        accepts_arg: false,
                    });
                }
            }
            let driver_label = runtime
                .driver_kind
                .map_or_else(|| "auto (ranked failover)".to_owned(), |k| k.to_string());
            state.picker = Some(PickerState::new(
                PickerKind::Mcp,
                format!("MCP & Harness Injection ({})", state.provider),
                Some(format!("Driver: {driver_label}")),
                items,
            ));
        }
        SlashCommand::Skills => {
            let mut lines = Vec::new();
            let counts = extension_tier_counts(&runtime.pi_compat.extensions);
            lines.push(format!(
                "Pi resources: {} packages · {} skills · {} prompts · {} themes · {} extensions",
                runtime.pi_compat.packages.len(),
                runtime.pi_compat.skills.len(),
                runtime.pi_compat.prompts.len(),
                runtime.pi_compat.themes.len(),
                runtime.pi_compat.extensions.len(),
            ));
            if !counts.is_empty() {
                let summary: Vec<String> =
                    counts.into_iter().map(|(k, v)| format!("{k}:{v}")).collect();
                lines.push(format!("  Extension tiers: {}", summary.join(" · ")));
            }
            if !runtime.pi_compat.skills.is_empty() {
                let names: Vec<&str> = runtime
                    .pi_compat
                    .skills
                    .iter()
                    .take(16)
                    .map(|s| s.name.as_str())
                    .collect();
                lines.push(format!("  Skills (/skill:<name>): {}", names.join(", ")));
            }
            if !runtime.pi_compat.prompts.is_empty() {
                let names: Vec<String> = runtime
                    .pi_compat
                    .prompts
                    .iter()
                    .map(|p| format!("/{}", p.name))
                    .collect();
                lines.push(format!("  Prompt templates: {}", names.join(", ")));
            }
            if let Some(ref b) = runtime.bridge {
                if !b.commands.is_empty() {
                    let cmds: Vec<String> =
                        b.commands.iter().map(|c| format!("/{}", c.name)).collect();
                    lines.push(format!("  Bridged commands: {}", cmds.join(", ")));
                }
                if !b.tools.is_empty() {
                    lines.push(format!("  Bridged MCP tools: {}", b.tools.join(", ")));
                }
            } else if runtime.driver_kind == Some(DriverKind::PiRpc)
                && !runtime.provider_commands.is_empty()
            {
                let cmds: Vec<String> = runtime
                    .provider_commands
                    .iter()
                    .take(16)
                    .map(|c| format!("/{}", c.name))
                    .collect();
                lines.push(format!("  Native Pi commands: {}", cmds.join(", ")));
            }
            state.push_notice(lines.join("\n"), NoticeLevel::Muted);
        }
        SlashCommand::Reload => {
            runtime.pi_compat = PiCompatRegistry::load(&config.pi_compat, cwd);
            if config.pi_compat.themes {
                let target = state.theme_name.clone();
                let _ = apply_theme_by_name(state, &runtime.pi_compat, &target);
            }
            if let Ok(cmds) = runtime.driver.list_commands().await {
                runtime.provider_commands = cmds;
            }
            sync_pi_resources(
                state,
                &runtime.pi_compat,
                runtime.bridge.as_ref(),
                &runtime.provider_commands,
            );
            state.files_loaded = false;
            state.set_notice(format!(
                "Reloaded ({} skills, {} prompts, {} themes)",
                runtime.pi_compat.skills.len(),
                runtime.pi_compat.prompts.len(),
                runtime.pi_compat.themes.len(),
            ));
        }
        SlashCommand::NewSession => {
            let current = state.provider.clone();
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &current, false, "new",
            )
            .await
            {
                state.push_notice(format!("New session failed: {err}"), NoticeLevel::Error);
            } else {
                state.items.clear();
                state.telemetry.reset();
                state.session_name = None;
                state.set_notice("Started a new session");
            }
        }
        SlashCommand::Custom { name, args } => {
            let is_native_pi_cmd = runtime.driver_kind == Some(DriverKind::PiRpc)
                && (runtime
                    .provider_commands
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&name))
                    || name.starts_with("skill:"));

            if is_native_pi_cmd {
                submit_prompt_text(
                    raw_input, raw_input, config, factory, cwd, store, session_id, state, runtime,
                )
                .await;
            } else if let Some(expanded) = runtime.pi_compat.expand_slash_input(raw_input) {
                match expanded {
                    ExpandedInput::Skill { expanded, .. }
                    | ExpandedInput::PromptTemplate { expanded, .. } => {
                        submit_prompt_text(
                            raw_input, &expanded, config, factory, cwd, store, session_id, state,
                            runtime,
                        )
                        .await;
                    }
                }
            } else if let Some(ref bridge) = runtime.bridge
                && bridge.has_command(&name)
            {
                if let Err(err) = bridge.run_command(&name, &args).await {
                    state.push_notice(
                        format!("Command '/{name}' failed: {err}"),
                        NoticeLevel::Error,
                    );
                }
            } else if runtime.driver_kind == Some(DriverKind::PiRpc) {
                submit_prompt_text(
                    raw_input, raw_input, config, factory, cwd, store, session_id, state, runtime,
                )
                .await;
            } else {
                state.push_notice(
                    format!("Unknown command '/{name}'. Type / for commands or /hotkeys."),
                    NoticeLevel::Error,
                );
            }
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn set_model_in_place(
    model_id: &str,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    match runtime.driver.set_model(model_id).await {
        Ok(()) => {
            let effective_model = runtime
                .driver
                .current_model()
                .unwrap_or_else(|| model_id.to_owned());
            state.model = Some(effective_model.clone());
            state.sync_context_window_from_models();
            let _ = store.update_session_runtime(
                session_id,
                &state.provider,
                Some(&effective_model),
                None,
            );
            let was_rate_limited = state.rate_limit_blocked;
            state.rate_limit_blocked = false;
            runtime.turn_blocked_by_error = false;
            runtime
                .herdr
                .report_metadata(&state.provider, state.model.as_deref());
            if was_rate_limited
                && !state.streaming
                && !state.running_bash
                && !state.has_pending_modal()
            {
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Idle, Some(session_id), None);
            }
            state.set_notice(format!("Model: {effective_model}"));
        }
        Err(CoreError::ProcessExited { .. }) if state.provider != "auto" => {
            state.provider_exited = true;
            let target = format!("{}:{model_id}", state.provider);
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, true, "handoff",
            )
            .await
            {
                state.push_notice(format!("Model switch failed: {err}"), NoticeLevel::Error);
            }
        }
        Err(err) => state.push_notice(format!("Model switch failed: {err}"), NoticeLevel::Error),
    }
}

/// Install a freshly started provider for the same Hux session: close the old driver,
/// record the new runtime and reset per-process UI state. Shared by provider reconnects and
/// working-directory moves.
#[allow(clippy::too_many_arguments)]
async fn adopt_restarted_driver(
    started: StartedSession,
    handoff_ctx: Option<String>,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
    start_source: &str,
) {
    let StartedSession {
        driver: new_driver,
        events: new_rx,
        bridge: new_bridge,
        bridge_events: new_bridge_rx,
        kind,
    } = started;

    if let Some(ref b) = runtime.bridge {
        b.shutdown().await;
    }
    let _ = runtime.driver.close().await;
    let new_commands = new_driver.list_commands().await.unwrap_or_default();
    if let Some(ref b) = new_bridge {
        b.notify_event("session_start", serde_json::json!({})).await;
    }

    let new_model = new_driver.current_model().or_else(|| state.model.clone());
    let new_native = new_driver.native_session_id();
    let _ = store.update_session_runtime(
        session_id,
        &state.provider,
        new_model.as_deref(),
        new_native.as_deref(),
    );

    state.model = new_model;
    if let Some(lvl) = new_driver.current_thinking_level() {
        state.thinking_level = lvl;
    }
    state.streaming = false;
    state.pending_approval = None;
    state.cached_models.clear();
    state.models_loaded = false;
    state.pending_dialog = None;
    state.rate_limit_blocked = false;
    clear_monitors(state, &runtime.herdr);
    state.status_badges.clear();
    state.above_widgets.clear();
    state.below_widgets.clear();
    runtime.models_rx = Some(spawn_model_prefetch(Arc::clone(&new_driver)));
    runtime.thinking_levels_rx = Some(spawn_thinking_prefetch(Arc::clone(&new_driver)));
    runtime.prompt_rx = None;
    runtime.driver = new_driver;
    runtime.events_rx = new_rx;
    state.provider_exited = false;
    runtime.bridge = new_bridge;
    runtime.bridge_rx = new_bridge_rx;
    runtime.provider_commands = new_commands;
    runtime.driver_kind = kind;
    if let Some(ctx) = handoff_ctx {
        runtime.pending_handoff = Some(ctx);
    }
    runtime.assistant_buf.clear();
    runtime.turn_blocked_by_error = false;
    sync_pi_resources(
        state,
        &runtime.pi_compat,
        runtime.bridge.as_ref(),
        &runtime.provider_commands,
    );
    if let Some(ref inbox_srv) = runtime.inbox {
        runtime.herdr.report_inbox(
            session_id,
            inbox_srv.socket_path(),
            state.approval,
            Some(start_source),
        );
    } else {
        runtime.herdr.report_session(session_id, Some(start_source));
    }
    runtime.herdr.report_metadata_with_approval(
        &state.provider,
        state.model.as_deref(),
        state.approval,
    );
    runtime
        .herdr
        .report_state(HerdrAgentState::Idle, Some(session_id), None);
}

/// Longest a remote directory listing or check may hold the event loop.
const DIRECTORY_IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Run blocking directory IO off the event loop, bounded by [`DIRECTORY_IO_TIMEOUT`] (a hung
/// network mount fails the request instead of stalling the conversation).
async fn directory_io<T: Send + 'static>(
    f: impl FnOnce() -> std::result::Result<T, hux_core::chat::ChatError> + Send + 'static,
) -> std::result::Result<T, hux_core::chat::ChatError> {
    use hux_core::chat::{ChatError, ChatErrorReason};
    match tokio::time::timeout(DIRECTORY_IO_TIMEOUT, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => Err(ChatError::new(
            ChatErrorReason::CommandFailed,
            "directory check failed",
        )),
        Err(_) => Err(ChatError::new(
            ChatErrorReason::CommandFailed,
            "directory check timed out",
        )),
    }
}

async fn list_directories_bounded_time(
    path: String,
) -> std::result::Result<hux_core::chat::ChatDirectoryListing, hux_core::chat::ChatError> {
    directory_io(move || hux_core::chat::list_directory(&path)).await
}

/// Move the live conversation to `path` (remote `set_directory`).
///
/// Idle only. Starts the same provider, model, thinking level and approval mode in the new
/// directory first; only once that succeeds is the old process closed, so a failed start leaves
/// the conversation running where it was. The Hux session id, transcript and chat epoch are
/// kept: the provider's native session belonged to the old directory, so the new process starts
/// fresh and receives the transcript as `<hux_handoff>` context with the next prompt (ranked
/// `auto` sessions get it as their resume transcript instead).
#[allow(clippy::too_many_arguments)]
async fn set_chat_directory(
    path: &str,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &mut PathBuf,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> std::result::Result<(hux_core::chat::ChatActionOutcome, String), hux_core::chat::ChatError>
{
    use hux_core::chat::{ChatActionOutcome, ChatError, ChatErrorReason};

    let idle = !(state.streaming
        || state.running_bash
        || state.has_pending_modal()
        || runtime.prompt_rx.is_some()
        || runtime.bash_rx.is_some());
    if !idle {
        return Err(ChatError::new(
            ChatErrorReason::Busy,
            "wait until the current turn, command, approval or dialog finishes",
        ));
    }
    if !(state.queued_steering.is_empty()
        && state.queued_followups.is_empty()
        && state.queued_agent_messages.is_empty())
    {
        return Err(ChatError::new(
            ChatErrorReason::Busy,
            "queued messages are waiting to run in the current directory",
        ));
    }
    let requested = path.to_owned();
    let target = directory_io(move || {
        let dir = hux_core::chat::resolve_directory(&requested)?;
        // The agent must be able to work there, not just see it.
        std::fs::read_dir(&dir)
            .map_err(|e| ChatError::invalid(format!("cannot open {requested}: {e}")))?;
        Ok(dir)
    })
    .await?;
    let shown = target.display().to_string();
    if target == *cwd {
        return Ok((
            ChatActionOutcome::Applied,
            format!("Working directory unchanged: {shown}"),
        ));
    }

    let pi_compat = PiCompatRegistry::load(&config.pi_compat, &target);
    let has_messages = store
        .get_messages(session_id)
        .is_ok_and(|msgs| !msgs.is_empty());
    let mut handoff_ctx = if has_messages {
        Some(
            store
                .build_handoff_context(session_id, 16_000)
                .map_err(|e| {
                    ChatError::new(
                        ChatErrorReason::CommandFailed,
                        format!("could not save conversation context: {e}"),
                    )
                })?,
        )
    } else {
        None
    };
    let mut start_opts = SessionStartOptions::new(
        state.provider.clone(),
        target.clone(),
        state.approval,
        state.model.clone(),
        None,
    );
    start_opts.thinking_level = Some(state.thinking_level);
    start_opts.emit_unsolicited_events = true;
    if state.provider == "auto" {
        start_opts.resume_transcript = handoff_ctx.take();
    }
    let started = start_selected(config, factory, &pi_compat, start_opts)
        .await
        .map_err(|e| {
            ChatError::new(
                ChatErrorReason::CommandFailed,
                format!(
                    "could not start {} in {shown}: {e}; still working in {}",
                    state.provider,
                    cwd.display()
                ),
            )
        })?;

    // Committed: the new process is running in `target`.
    settle_journal_on_switch(store, state, runtime);
    if !cfg!(test) {
        // Keel derives the pane's cwd (and its resume record) from this process.
        let _ = std::env::set_current_dir(&target);
    }
    target.clone_into(cwd);
    state.cwd.clone_from(&target);
    state.git_branch = app::detect_git_branch(&target);
    state.cached_files.clear();
    state.files_loaded = false;
    runtime.pi_compat = pi_compat;
    adopt_restarted_driver(
        started,
        handoff_ctx,
        store,
        session_id,
        state,
        runtime,
        "cwd",
    )
    .await;
    let persisted = store
        .set_session_cwd(
            session_id,
            &target.to_string_lossy(),
            runtime.driver.native_session_id().as_deref(),
        )
        .is_ok();
    let notice = format!("Working directory: {shown}");
    state.push_notice(
        if has_messages {
            format!("{notice}. Conversation context carries over with your next prompt.")
        } else {
            notice.clone()
        },
        NoticeLevel::Muted,
    );
    if !persisted {
        state.push_notice(
            "Could not save the new working directory; resuming may reopen the old one.",
            NoticeLevel::Warning,
        );
    }
    Ok((ChatActionOutcome::Applied, notice))
}

/// Respawn the active provider after an unexpected exit while staying in the same
/// Hux session. Resumes the provider's native session when possible, falling back
/// to a fresh process seeded with `<hux_handoff>` transcript context.
#[allow(clippy::too_many_arguments)]
async fn reconnect_exited_provider(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> Result<()> {
    settle_journal_on_switch(store, state, runtime);

    let resume_native_id = runtime.driver.native_session_id().or_else(|| {
        store
            .get_session(session_id)
            .ok()
            .flatten()
            .and_then(|rec| rec.native_session_id)
    });
    let has_messages = store
        .get_messages(session_id)
        .is_ok_and(|msgs| !msgs.is_empty());

    let (started, handoff_ctx) = if state.provider == "auto" {
        let mut start_opts = SessionStartOptions::new(
            "auto".to_owned(),
            cwd.to_path_buf(),
            state.approval,
            None,
            resume_native_id,
        );
        start_opts.thinking_level = Some(state.thinking_level);
        start_opts.emit_unsolicited_events = true;
        if has_messages {
            start_opts.resume_transcript = store.build_handoff_context(session_id, 16_000).ok();
        }
        let started = start_selected(config, factory, &runtime.pi_compat, start_opts).await?;
        (started, None)
    } else {
        let mut resumed = None;
        if let Some(native_id) = resume_native_id {
            let mut resume_opts = SessionStartOptions::new(
                state.provider.clone(),
                cwd.to_path_buf(),
                state.approval,
                state.model.clone(),
                Some(native_id),
            );
            resume_opts.thinking_level = Some(state.thinking_level);
            resume_opts.emit_unsolicited_events = true;
            if let Ok(started) =
                start_selected(config, factory, &runtime.pi_compat, resume_opts).await
            {
                resumed = Some(started);
            }
        }
        if let Some(started) = resumed {
            (started, None)
        } else {
            let mut fresh_opts = SessionStartOptions::new(
                state.provider.clone(),
                cwd.to_path_buf(),
                state.approval,
                state.model.clone(),
                None,
            );
            fresh_opts.thinking_level = Some(state.thinking_level);
            fresh_opts.emit_unsolicited_events = true;
            let started = start_selected(config, factory, &runtime.pi_compat, fresh_opts).await?;
            let ctx = if has_messages {
                Some(store.build_handoff_context(session_id, 16_000)?)
            } else {
                None
            };
            (started, ctx)
        }
    };

    adopt_restarted_driver(
        started,
        handoff_ctx,
        store,
        session_id,
        state,
        runtime,
        "reconnect",
    )
    .await;

    let display_target =
        format_provider_target_label(&state.provider, state.model.as_deref(), None);
    state.push_notice(
        format!("Reconnected to '{display_target}'."),
        NoticeLevel::Muted,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn switch_provider(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
    target: &str,
    with_handoff: bool,
    start_source: &str,
) -> Result<()> {
    let resolved = config.parse_provider_target(target)?;
    let requested_thinking = resolved.thinking_level()?;

    // The old driver is replaced below, so its turn ends here. Save it first
    // so the handoff includes everything streamed so far.
    settle_journal_on_switch(store, state, runtime);

    let handoff_ctx = if with_handoff {
        Some(store.build_handoff_context(session_id, 16_000)?)
    } else {
        None
    };

    let mut start_opts = SessionStartOptions::new(
        resolved.provider.clone(),
        cwd.to_path_buf(),
        state.approval,
        resolved.model.clone(),
        None,
    );
    start_opts.thinking_level = requested_thinking.or(Some(state.thinking_level));
    start_opts.require_model = resolved.model.is_some();
    start_opts.emit_unsolicited_events = true;
    let StartedSession {
        driver: new_driver,
        events: new_rx,
        bridge: new_bridge,
        bridge_events: new_bridge_rx,
        kind,
    } = start_selected(config, factory, &runtime.pi_compat, start_opts).await?;
    if let Some(ref b) = runtime.bridge {
        b.shutdown().await;
    }
    let _ = runtime.driver.close().await;
    let new_commands = new_driver.list_commands().await.unwrap_or_default();
    if let Some(ref b) = new_bridge {
        b.notify_event("session_start", serde_json::json!({})).await;
    }

    let new_model = new_driver.current_model().or_else(|| resolved.model.clone());
    let new_native = new_driver.native_session_id();

    if with_handoff {
        let _ = store.update_session_runtime(
            session_id,
            &resolved.provider,
            new_model.as_deref(),
            new_native.as_deref(),
        );
    } else {
        let rec = store.create_session(
            "TUI session",
            &resolved.provider,
            new_model.as_deref(),
            &cwd.to_string_lossy(),
            new_native.as_deref(),
        )?;
        session_id.clone_from(&rec.id);
        state.session_id = rec.id;
        state.session_name = None;
        runtime.title.reset(TitleSource::None);
        runtime.herdr.report_title(None);
        state.telemetry.reset();
    }

    state.provider.clone_from(&resolved.provider);
    state.model = new_model;
    if let Some(lvl) = new_driver.current_thinking_level().or(requested_thinking) {
        state.thinking_level = lvl;
    }
    state.streaming = false;
    state.pending_approval = None;
    state.cached_models.clear();
    state.models_loaded = false;
    state.pending_dialog = None;
    state.rate_limit_blocked = false;
    clear_monitors(state, &runtime.herdr);
    state.status_badges.clear();
    state.above_widgets.clear();
    state.below_widgets.clear();
    runtime.models_rx = Some(spawn_model_prefetch(Arc::clone(&new_driver)));
    runtime.thinking_levels_rx = Some(spawn_thinking_prefetch(Arc::clone(&new_driver)));
    runtime.prompt_rx = None;
    runtime.driver = new_driver;
    runtime.events_rx = new_rx;
    state.provider_exited = false;
    runtime.bridge = new_bridge;
    runtime.bridge_rx = new_bridge_rx;
    runtime.provider_commands = new_commands;
    runtime.driver_kind = kind;
    runtime.pending_handoff = handoff_ctx;
    runtime.assistant_buf.clear();
    runtime.turn_blocked_by_error = false;
    sync_pi_resources(
        state,
        &runtime.pi_compat,
        runtime.bridge.as_ref(),
        &runtime.provider_commands,
    );
    if let Some(ref inbox_srv) = runtime.inbox {
        runtime.herdr.report_inbox(
            session_id,
            inbox_srv.socket_path(),
            state.approval,
            Some(start_source),
        );
    } else {
        runtime.herdr.report_session(session_id, Some(start_source));
    }
    runtime.herdr.report_metadata_with_approval(
        &state.provider,
        state.model.as_deref(),
        state.approval,
    );
    runtime
        .herdr
        .report_state(HerdrAgentState::Idle, Some(session_id), None);

    let display_target = format_provider_target_label(
        &resolved.provider,
        state.model.as_deref(),
        resolved.effort.as_deref(),
    );
    if with_handoff {
        state.push_notice(
            format!(
                "Handed off transcript to '{display_target}'. Your next prompt includes full context."
            ),
            NoticeLevel::Muted,
        );
    } else {
        state.set_notice(format!("Switched provider to {display_target}"));
    }
    Ok(())
}

/// Render an `AppState` snapshot into a 24-bit ANSI string (for screenshot testing & visual fidelity verification).
#[must_use]
pub fn render_state_to_ansi(state: &mut AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| draw_ui(frame, state))
        .expect("draw ui");
    buffer_to_ansi(terminal.backend().buffer())
}

fn buffer_to_ansi(buf: &ratatui::buffer::Buffer) -> String {
    let area = buf.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut cur_foreground = Color::Reset;
        let mut cur_background = Color::Reset;
        let mut cur_modifier = Modifier::empty();
        for x in area.left()..area.right() {
            let cell = &buf[(x, y)];
            if cell.fg != cur_foreground
                || cell.bg != cur_background
                || cell.modifier != cur_modifier
            {
                out.push_str("\x1b[0m");
                if cell.modifier.contains(Modifier::BOLD) {
                    out.push_str("\x1b[1m");
                }
                if cell.modifier.contains(Modifier::DIM) {
                    out.push_str("\x1b[2m");
                }
                if cell.modifier.contains(Modifier::ITALIC) {
                    out.push_str("\x1b[3m");
                }
                if cell.modifier.contains(Modifier::UNDERLINED) {
                    out.push_str("\x1b[4m");
                }
                if cell.modifier.contains(Modifier::REVERSED) {
                    out.push_str("\x1b[7m");
                }
                push_ansi_color(&mut out, cell.fg, false);
                push_ansi_color(&mut out, cell.bg, true);
                cur_foreground = cell.fg;
                cur_background = cell.bg;
                cur_modifier = cell.modifier;
            }
            out.push_str(cell.symbol());
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

fn push_ansi_color(out: &mut String, color: Color, is_bg: bool) {
    use std::fmt::Write as _;
    let base = if is_bg { 40 } else { 30 };
    let bright = if is_bg { 100 } else { 90 };
    let ext = if is_bg { 48 } else { 38 };
    match color {
        Color::Reset => {}
        Color::Black => {
            let _ = write!(out, "\x1b[{base}m");
        }
        Color::Red => {
            let _ = write!(out, "\x1b[{}m", base + 1);
        }
        Color::Green => {
            let _ = write!(out, "\x1b[{}m", base + 2);
        }
        Color::Yellow => {
            let _ = write!(out, "\x1b[{}m", base + 3);
        }
        Color::Blue => {
            let _ = write!(out, "\x1b[{}m", base + 4);
        }
        Color::Magenta => {
            let _ = write!(out, "\x1b[{}m", base + 5);
        }
        Color::Cyan => {
            let _ = write!(out, "\x1b[{}m", base + 6);
        }
        Color::Gray => {
            let _ = write!(out, "\x1b[{}m", base + 7);
        }
        Color::DarkGray => {
            let _ = write!(out, "\x1b[{bright}m");
        }
        Color::LightRed => {
            let _ = write!(out, "\x1b[{}m", bright + 1);
        }
        Color::LightGreen => {
            let _ = write!(out, "\x1b[{}m", bright + 2);
        }
        Color::LightYellow => {
            let _ = write!(out, "\x1b[{}m", bright + 3);
        }
        Color::LightBlue => {
            let _ = write!(out, "\x1b[{}m", bright + 4);
        }
        Color::LightMagenta => {
            let _ = write!(out, "\x1b[{}m", bright + 5);
        }
        Color::LightCyan => {
            let _ = write!(out, "\x1b[{}m", bright + 6);
        }
        Color::White => {
            let _ = write!(out, "\x1b[{}m", bright + 7);
        }
        Color::Indexed(n) => {
            let _ = write!(out, "\x1b[{ext};5;{n}m");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, "\x1b[{ext};2;{r};{g};{b}m");
        }
    }
}

fn upsert_subagent(state: &mut AppState, entry: SubagentEntry) {
    if let Some(existing) = state
        .subagents
        .iter_mut()
        .find(|s| !entry.pane_id.is_empty() && s.pane_id == entry.pane_id)
    {
        *existing = entry;
    } else {
        state.subagents.push(entry);
    }
}

fn maybe_record_subagent_from_tool(
    state: &mut AppState,
    title: &str,
    kind: Option<&str>,
    status: hux_core::ToolCallStatus,
    output: Option<&str>,
) {
    let key = kind.unwrap_or(title).to_ascii_lowercase();
    if !matches!(key.as_str(), "keel_fork_agent" | "fork_thread") {
        return;
    }
    if status != hux_core::ToolCallStatus::Completed {
        return;
    }
    let Some(raw) = output.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return;
    };
    let Some(pane_id) = val.get("pane_id").and_then(|v| v.as_str()) else {
        return;
    };
    let entry = SubagentEntry {
        pane_id: pane_id.to_owned(),
        title: val
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Subagent")
            .to_owned(),
        provider: val
            .get("provider")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        model: val.get("model").and_then(|v| v.as_str()).map(str::to_owned),
        worktree: val
            .get("worktree")
            .and_then(|v| v.as_str())
            .unwrap_or("isolated")
            .to_owned(),
        branch: val
            .get("branch")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned(),
        status: "working".to_owned(),
    };
    upsert_subagent(state, entry);
}

fn resolve_keel_bin() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("keel");
        if sibling.is_file() {
            return sibling;
        }
    }
    std::path::PathBuf::from("keel")
}

/// Parse `/fork [-p provider] [-m model] [-t title] [--shared] [--split] [--tab] [--approval mode] [--focus] <prompt>`.
fn parse_fork_slash_args(raw: &str) -> std::result::Result<(Vec<String>, String), String> {
    let mut keel_args = Vec::new();
    let mut prompt_tokens = Vec::new();
    let mut iter = raw.split_whitespace().peekable();
    let mut parsing_flags = true;
    while let Some(tok) = iter.next() {
        if parsing_flags {
            match tok {
                "--" => {
                    parsing_flags = false;
                }
                "-p" | "--provider" | "-m" | "--model" | "-t" | "--title" | "--approval"
                | "--worktree" | "--placement" | "-d" | "--direction" | "-b" | "--branch" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| format!("missing value for {tok}"))?;
                    keel_args.push(tok.to_owned());
                    keel_args.push(val.to_owned());
                }
                "--shared" | "--split" | "--tab" | "--focus" => {
                    keel_args.push(tok.to_owned());
                }
                other if other.starts_with('-') => {
                    return Err(format!("unknown /fork flag: {other}"));
                }
                other => {
                    parsing_flags = false;
                    prompt_tokens.push(other);
                }
            }
        } else {
            prompt_tokens.push(tok);
        }
    }
    let prompt = prompt_tokens.join(" ");
    if prompt.trim().is_empty() {
        return Err("missing prompt after /fork options".to_owned());
    }
    Ok((keel_args, prompt))
}

async fn run_keel_fork_command(raw: &str, cwd: &Path) -> std::result::Result<SubagentEntry, String> {
    let (flag_args, prompt) = parse_fork_slash_args(raw)?;
    let bin = resolve_keel_bin();
    let output = tokio::process::Command::new(&bin)
        .arg("fork")
        .arg("--json")
        .args(&flag_args)
        .arg(&prompt)
        .current_dir(cwd)
        .output()
        .await
        .map_err(|e| format!("failed to run {}: {e}", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            "keel fork failed".to_owned()
        } else {
            stderr
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let val: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("invalid JSON from keel fork: {e}"))?;
    Ok(SubagentEntry {
        pane_id: val["pane_id"].as_str().unwrap_or("").to_owned(),
        title: val["title"].as_str().unwrap_or("Subagent").to_owned(),
        provider: val["provider"].as_str().map(str::to_owned),
        model: val["model"].as_str().map(str::to_owned),
        worktree: val["worktree"].as_str().unwrap_or("isolated").to_owned(),
        branch: val["branch"].as_str().unwrap_or("").to_owned(),
        status: "working".to_owned(),
    })
}

async fn refresh_keel_subagents(state: &mut AppState) -> std::result::Result<Vec<SubagentEntry>, String> {
    let self_pane = std::env::var("KEEL_BLOCK")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "not running inside a Keel pane (KEEL_BLOCK unset)".to_owned())?;
    let bin = resolve_keel_bin();
    let output = tokio::process::Command::new(&bin)
        .args(["block", "ls", "--json"])
        .output()
        .await
        .map_err(|e| format!("failed to run {}: {e}", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            "keel block ls failed".to_owned()
        } else {
            stderr
        });
    }
    let val: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid JSON from keel block ls: {e}"))?;
    let arr = val
        .as_array()
        .ok_or_else(|| "expected JSON array from keel block ls".to_owned())?;
    let mut found = Vec::new();
    for p in arr {
        if p.get("parent_pane_id").and_then(|v| v.as_str()) != Some(self_pane.as_str()) {
            continue;
        }
        let pane_id = p.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let title = p
            .get("label")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| p.get("title").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
            .unwrap_or("Subagent")
            .to_owned();
        let provider = p
            .get("app")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| p.get("program").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
            .map(str::to_owned);
        let status = p
            .get("status")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("idle")
            .to_owned();
        let existing = state.subagents.iter().find(|s| s.pane_id == pane_id);
        let entry = SubagentEntry {
            pane_id,
            title,
            provider: provider.or_else(|| existing.and_then(|e| e.provider.clone())),
            model: existing.and_then(|e| e.model.clone()),
            worktree: existing.map(|e| e.worktree.clone()).unwrap_or_default(),
            branch: existing.map(|e| e.branch.clone()).unwrap_or_default(),
            status,
        };
        found.push(entry);
    }
    for sub in &found {
        upsert_subagent(state, sub.clone());
    }
    Ok(found)
}

#[cfg(all(test, unix))]
mod herdr_tui_tests {
    use super::*;
    use async_trait::async_trait;
    use hux_core::{
        ApprovalOption, ApprovalRequest, DriverCapabilities, HerdrConfig, ProviderConfig,
        RateLimitInfo,
    };
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    struct StubSession {
        provider: String,
        model: Option<String>,
    }

    #[async_trait]
    impl DriverSession for StubSession {
        fn provider_name(&self) -> &str {
            &self.provider
        }

        fn native_session_id(&self) -> Option<String> {
            Some(format!("native-{}", self.provider))
        }

        fn current_model(&self) -> Option<String> {
            self.model.clone()
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn send_prompt(&self, _prompt: &str) -> Result<()> {
            Ok(())
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn respond_approval(
            &self,
            _request_id: &str,
            _decision: ApprovalDecision,
        ) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, _model: &str) -> Result<()> {
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    struct StubFactory;

    #[async_trait]
    impl DriverFactory for StubFactory {
        async fn start(
            &self,
            provider_name: &str,
            _provider_cfg: &ProviderConfig,
            opts: SessionStartOptions,
        ) -> Result<(
            Arc<dyn DriverSession>,
            mpsc::UnboundedReceiver<RuntimeEvent>,
        )> {
            let (_tx, rx) = mpsc::unbounded_channel();
            Ok((
                Arc::new(StubSession {
                    provider: provider_name.to_owned(),
                    model: opts.model.or_else(|| Some("stub-model".to_owned())),
                }),
                rx,
            ))
        }
    }

    fn spawn_mock_herdr_server(
        sock_path: &Path,
        expected: usize,
    ) -> tokio::task::JoinHandle<Vec<Value>> {
        let listener = UnixListener::bind(sock_path).expect("bind mock herdr socket");
        tokio::spawn(async move {
            let mut msgs = Vec::with_capacity(expected);
            for _ in 0..expected {
                let (stream, _) = listener.accept().await.expect("accept");
                let (reader, mut writer) = stream.into_split();
                let mut line = String::new();
                let mut buf = BufReader::new(reader);
                buf.read_line(&mut line).await.expect("read line");
                let val: Value = serde_json::from_str(line.trim()).expect("valid json");
                let id = val["id"].as_str().unwrap_or("").to_owned();
                let resp = json!({ "id": id, "result": { "type": "ok" } });
                writer
                    .write_all(format!("{resp}\n").as_bytes())
                    .await
                    .expect("write ok");
                msgs.push(val);
            }
            msgs
        })
    }

    fn short_test_socket_path(prefix: &str) -> PathBuf {
        let short = uuid::Uuid::new_v4().simple().to_string();
        PathBuf::from("/tmp").join(format!("{prefix}-{}.sock", &short[..8]))
    }

    #[tokio::test]
    async fn tui_reports_working_blocked_working_idle_and_session_switches() {
        let sock_path = short_test_socket_path("ua-tui");
        let server = spawn_mock_herdr_server(&sock_path, 17);

        let config = Config::default();
        let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
        let store = SessionStore::open_in_memory().expect("in-memory store");
        let rec = store
            .create_session("Test", "pi", Some("stub-model"), "/tmp", None)
            .expect("create session");
        let mut session_id = rec.id.clone();

        let (_tx, rx) = mpsc::unbounded_channel();
        let mut state = AppState::new(
            "pi".to_owned(),
            Some("stub-model".to_owned()),
            ApprovalMode::Ask,
            session_id.clone(),
        );
        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
            driver: Arc::new(StubSession {
                provider: "pi".to_owned(),
                model: Some("stub-model".to_owned()),
            }),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::from_config(HerdrConfig::new(&sock_path, "w1:p9")),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };

        // 1. Submit prompt via Enter
        state.editor.set_text("hello world".to_owned());
        handle_key_event(
            KeyEvent::from(KeyCode::Enter),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut session_id,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("submit prompt");

        // 2. ApprovalRequested opens -> blocked
        handle_runtime_event(
            RuntimeEvent::ApprovalRequested(ApprovalRequest {
                request_id: "req-1".to_owned(),
                title: "Run shell command".to_owned(),
                tool_name: Some("bash".to_owned()),
                detail: Some("ls -la".to_owned()),
                raw_input: None,
                options: vec![ApprovalOption {
                    id: "allow".to_owned(),
                    label: "Allow once".to_owned(),
                    kind: ApprovalOptionKind::AllowOnce,
                }],
            }),
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &session_id,
        );

        // 3. Approve with 'y' -> working
        handle_key_event(
            KeyEvent::from(KeyCode::Char('y')),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut session_id,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("approve");

        // A stale monitor completion must not settle the requested prompt.
        handle_runtime_event(
            RuntimeEvent::BackgroundTurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &session_id,
        );
        assert!(state.streaming);

        // 4. TurnCompleted -> idle
        handle_runtime_event(
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &session_id,
        );

        // Badge updates aren't turns. Only monitor edges reach the host, and
        // a wake must become Working before the last monitor is cleared.
        for (key, text) in [
            ("build", "ok"),
            ("pi-monitor", "two"),
            ("pi-monitor", "one"),
            ("pi-monitor", " "),
        ] {
            handle_runtime_event(
                RuntimeEvent::UiStatus {
                    key: key.into(),
                    text: Some(text.into()),
                },
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &session_id,
            );
        }
        assert!(state.monitor_clear_at.is_some());
        for event in [
            RuntimeEvent::BackgroundTurnStarted,
            RuntimeEvent::BackgroundTurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
        ] {
            let starting = matches!(event, RuntimeEvent::BackgroundTurnStarted);
            handle_runtime_event(
                event,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &session_id,
            );
            assert_eq!(state.background_turn, starting);
        }
        assert!(state.monitor_clear_at.is_none());

        // 5-7. /provider codex -> new session reported
        let original_sid = session_id.clone();
        handle_slash_command(
            SlashCommand::SwitchProvider(Some("codex".to_owned())),
            "/provider codex",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut session_id,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("switch provider");
        let switched_sid = session_id.clone();
        assert_ne!(original_sid, switched_sid);

        // 8-10. /handoff claude -> keeps switched_sid, updates session & metadata
        handle_slash_command(
            SlashCommand::Handoff(Some("claude".to_owned())),
            "/handoff claude",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut session_id,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("handoff");
        assert_eq!(session_id, switched_sid);

        // 11. Shutdown releases pane
        runtime.herdr.release_and_shutdown().await;

        let msgs = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msgs.len(), 17);
        assert_eq!(msgs[0]["params"]["tokens"]["title"], "hello world");
        assert_eq!(msgs[1]["params"]["state"], "working");
        assert_eq!(msgs[2]["params"]["state"], "blocked");
        assert_eq!(msgs[3]["params"]["state"], "working");
        assert_eq!(msgs[4]["params"]["state"], "idle");
        assert_eq!(msgs[5]["params"]["tokens"]["monitoring"], true);
        assert_eq!(msgs[6]["params"]["state"], "working");
        assert_eq!(msgs[7]["params"]["tokens"]["monitoring"], false);
        assert_eq!(msgs[8]["params"]["state"], "idle");
        assert!(msgs[9]["params"]["tokens"]["title"].is_null());
        assert_eq!(msgs[10]["params"]["session_start_source"], "switch");
        assert_eq!(msgs[11]["params"]["display_agent"], "hux (codex)");
        assert_eq!(msgs[13]["params"]["session_start_source"], "handoff");
        assert_eq!(msgs[14]["params"]["display_agent"], "hux (claude)");
        assert_eq!(msgs[16]["method"], "pane.release_agent");

        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn fatal_and_rate_limit_errors_report_blocked_and_survive_error_turn_completion() {
        let sock_path = short_test_socket_path("ua-err");
        let server = spawn_mock_herdr_server(&sock_path, 4);

        let store = SessionStore::open_in_memory().expect("in-memory store");
        let rec = store
            .create_session("Test", "claude", None, "/tmp", None)
            .expect("create session");
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut state = AppState::new("claude".to_owned(), None, ApprovalMode::Ask, rec.id.clone());
        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
            driver: Arc::new(StubSession {
                provider: "claude".to_owned(),
                model: None,
            }),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::from_config(HerdrConfig::new(&sock_path, "w1:p2")),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::ClaudeStreamJson),
        };

        let before = state.items.len();
        for (status, overage_allowed) in [
            ("allowed", false),
            ("allowed_warning", false),
            ("rejected", true),
        ] {
            handle_runtime_event(
                RuntimeEvent::RateLimit(RateLimitInfo {
                    overage_allowed,
                    status: status.to_owned(),
                    limit_type: Some("seven_day".to_owned()),
                    resets_at: None,
                    message: Some("out_of_credits".to_owned()),
                }),
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &rec.id,
            );
            assert_eq!(state.items.len(), before);
            assert!(!state.rate_limit_blocked);
        }
        handle_runtime_event(
            RuntimeEvent::RateLimit(RateLimitInfo {
                overage_allowed: false,
                status: "rejected".to_owned(),
                limit_type: Some("five_hour".to_owned()),
                resets_at: None,
                message: Some("limit reached".to_owned()),
            }),
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        assert_eq!(state.items.len(), before + 1);
        assert!(state.rate_limit_blocked);
        handle_runtime_event(
            RuntimeEvent::Error {
                message: "ACP process exited during turn".to_owned(),
                fatal: true,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        handle_runtime_event(
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::Error,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        handle_runtime_event(
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        runtime.herdr.release_and_shutdown().await;

        let msgs = server.await.expect("server join");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["params"]["state"], "blocked");
        assert_eq!(msgs[1]["params"]["state"], "blocked");
        assert_eq!(msgs[2]["params"]["state"], "idle");
        assert_eq!(msgs[3]["method"], "pane.release_agent");

        let _ = std::fs::remove_file(&sock_path);
    }
}

#[cfg(test)]
mod pi_fidelity_tests {
    use super::*;
    use async_trait::async_trait;
    use hux_core::{DriverCapabilities, ProviderConfig, ToolCallStatus, UsageStats};
    use serde_json::json;
    use tokio::sync::Mutex;

    struct ModelStubSession {
        provider: String,
        model: Mutex<Option<String>>,
        thinking: Mutex<ThinkingLevel>,
        approval: Mutex<ApprovalMode>,
        models: Vec<ModelInfo>,
    }

    #[async_trait]
    impl DriverSession for ModelStubSession {
        fn provider_name(&self) -> &str {
            &self.provider
        }

        fn native_session_id(&self) -> Option<String> {
            None
        }

        fn current_model(&self) -> Option<String> {
            self.model.try_lock().ok().and_then(|g| g.clone())
        }

        fn current_thinking_level(&self) -> Option<ThinkingLevel> {
            self.thinking.try_lock().ok().map(|g| *g)
        }

        async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
            *self.thinking.lock().await = level;
            Ok(())
        }

        async fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
            if mode == ApprovalMode::Plan {
                return Err(hux_core::CoreError::Config("mock rejected policy".into()));
            }
            *self.approval.lock().await = mode;
            Ok(())
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn send_prompt(&self, _prompt: &str) -> Result<()> {
            Ok(())
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn respond_approval(
            &self,
            _request_id: &str,
            _decision: ApprovalDecision,
        ) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, model: &str) -> Result<()> {
            *self.model.lock().await = Some(model.to_owned());
            Ok(())
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>> {
            Ok(self.models.clone())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    struct StubFactory;

    #[async_trait]
    impl DriverFactory for StubFactory {
        async fn start(
            &self,
            provider_name: &str,
            _provider_cfg: &ProviderConfig,
            opts: SessionStartOptions,
        ) -> Result<(
            Arc<dyn DriverSession>,
            mpsc::UnboundedReceiver<RuntimeEvent>,
        )> {
            let (_tx, rx) = mpsc::unbounded_channel();
            Ok((
                Arc::new(ModelStubSession {
                    provider: provider_name.to_owned(),
                    model: Mutex::new(opts.model),
                    thinking: Mutex::new(opts.thinking_level.unwrap_or(ThinkingLevel::Medium)),
                    approval: Mutex::new(opts.approval),
                    models: Vec::new(),
                }),
                rx,
            ))
        }
    }

    #[tokio::test]
    async fn shift_tab_cycles_thinking_and_ctrl_l_opens_model_picker() {
        let config = Config::default();
        let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("Test", "pi", Some("ai-router/gpt-6.1-sol"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let (_tx, rx) = mpsc::unbounded_channel();

        let models = vec![
            ModelInfo {
                id: "ai-router/gpt-6.1-sol".to_owned(),
                name: "GPT-6.1 Sol".to_owned(),
                provider: Some("ai-router".to_owned()),
                context_window: Some(872_000),
                supports_reasoning: Some(true),
            },
            ModelInfo {
                id: "ai-router/claude-opus-5".to_owned(),
                name: "Claude Opus 5".to_owned(),
                provider: Some("ai-router".to_owned()),
                context_window: Some(200_000),
                supports_reasoning: Some(true),
            },
        ];

        let driver = Arc::new(ModelStubSession {
            provider: "pi".to_owned(),
            model: Mutex::new(Some("ai-router/gpt-6.1-sol".to_owned())),
            thinking: Mutex::new(ThinkingLevel::Medium),
            approval: Mutex::new(ApprovalMode::Ask),
            models: models.clone(),
        });

        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            sid.clone(),
        );
        state.cached_models = models;
        state.models_loaded = true;

        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
            driver: driver.clone(),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };

        // Both settings and the slash command must reach the existing session.
        toggle_setting("approval", &mut state, &runtime).await;
        assert_eq!(state.approval, ApprovalMode::AutoEdit);
        assert_eq!(*driver.approval.lock().await, ApprovalMode::AutoEdit);
        handle_slash_command(
            SlashCommand::Approval(Some("yolo".into())),
            "/approval yolo",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.approval, ApprovalMode::Yolo);
        assert_eq!(*driver.approval.lock().await, ApprovalMode::Yolo);
        // Rejected updates must not leave a misleading local setting behind.
        apply_approval_mode(ApprovalMode::Plan, &mut state, &runtime).await;
        assert_eq!(state.approval, ApprovalMode::Yolo);
        assert_eq!(*driver.approval.lock().await, ApprovalMode::Yolo);

        // Shift+Tab cycles thinking medium -> high and propagates to driver
        handle_key_event(
            KeyEvent::from(KeyCode::BackTab),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.thinking_level, ThinkingLevel::High);
        assert_eq!(driver.current_thinking_level(), Some(ThinkingLevel::High));

        // Ctrl+L opens model selector
        handle_key_event(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.picker.as_ref().map(|p| p.kind), Some(PickerKind::Model));

        // Select Claude Opus 5
        handle_key_event(
            KeyEvent::from(KeyCode::Down),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        handle_key_event(
            KeyEvent::from(KeyCode::Enter),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.picker.is_none());
        assert_eq!(state.model.as_deref(), Some("ai-router/claude-opus-5"));
        assert_eq!(state.telemetry.context_window, Some(200_000));
    }

    #[test]
    fn startup_banner_shows_hux_mark_not_pi_logo() {
        let mut state = AppState::with_cwd(
            PathBuf::from("/srv/dev/worktrees/hux"),
            "pi".to_owned(),
            None,
            ApprovalMode::Ask,
            "12345678-abcd".to_owned(),
        );
        let ansi = render_state_to_ansi(&mut state, 100, 12);
        assert!(ansi.contains("█▄▄█ █  █ ▀▄▀"));
        assert!(ansi.contains("█  █ █▄▄█ ▄▀▄"));
        assert!(ansi.contains(&format!("hux v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!ansi.contains("▀▀█"));
        assert!(!ansi.contains("█▀ █"));
    }

    #[test]
    fn zen_mode_centers_content_and_adapts_to_resize() {
        let mut state = AppState::new("pi".to_owned(), None, ApprovalMode::Ask, "test".to_owned());
        let _ = render_state_to_ansi(&mut state, 161, 24);
        assert_eq!(state.screen.area.width, 161);

        state.zen_width = Some(90);
        for (width, left, expected) in [(161, 35, 90), (80, 0, 80)] {
            let _ = render_state_to_ansi(&mut state, width, 24);
            for area in [
                state.screen.transcript_inner,
                state.screen.composer_inner.unwrap(),
            ] {
                assert_eq!((area.x, area.width), (left, expected));
            }
        }
    }

    #[test]
    fn tool_output_carriage_returns_never_reach_the_terminal() {
        // `git rebase main 2>&1 | tail -2` yields `Rebasing (1/1)\rSuccessfully…`.
        // A raw `\r` sent the real cursor to column 0, painting stray copies
        // left of the Zen column that Ratatui's diff never erased.
        let mut state = AppState::new("pi".to_owned(), None, ApprovalMode::Ask, "test".to_owned());
        state.zen_width = Some(90);
        state.items.push(TranscriptItem::Tool {
            id: "tc1".to_owned(),
            title: "bash".to_owned(),
            kind: Some("execute".to_owned()),
            status: ToolCallStatus::Completed,
            input: Some(json!({"command": "git rebase main 2>&1 | tail -2"})),
            output: Some(
                "Rebasing (1/1)\rSuccessfully rebased and updated refs/heads/x.\n\x1b[32mok\x1b[0m\tdone\x07"
                    .to_owned(),
            ),
            images: Vec::new(),
        });
        let _ = render_state_to_ansi(&mut state, 161, 30);
        let buf = &state.screen.buffer;
        let text: String = (0..buf.area.height)
            .map(|y| {
                let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                row + "\n"
            })
            .collect();
        assert!(text.contains("Successfully rebased and updated refs/heads/x."), "{text}");
        assert!(!text.contains("Rebasing"), "{text}");
        assert!(text.contains("ok      done"), "{text}");
        let bad: Vec<_> = state
            .screen
            .buffer
            .content
            .iter()
            .filter(|c| c.symbol().chars().any(char::is_control))
            .map(|c| c.symbol().to_owned())
            .collect();
        assert!(bad.is_empty(), "control characters in rendered cells: {bad:?}");
    }

    #[test]
    fn pi_layout_has_no_approval_cruft_and_renders_footer_and_cards() {
        let mut state = AppState::with_cwd(
            PathBuf::from("/srv/dev/worktrees/hux"),
            "pi".to_owned(),
            Some("ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            "12345678-abcd".to_owned(),
        );
        state.git_branch = Some("main".to_owned());
        state.thinking_level = ThinkingLevel::High;
        state.hide_thinking = true;
        state.telemetry.record(&UsageStats {
            input_tokens: Some(26_000),
            output_tokens: Some(560),
            cache_read_tokens: Some(20_000),
            cache_write_tokens: None,
            cost_usd: Some(0.029),
            context_tokens: Some(25_340),
            context_window: Some(872_000),
        });
        state.items.push(TranscriptItem::User {
            text: "Check Cargo.toml and run cargo --version".to_owned(),
        });
        state.items.push(TranscriptItem::Tool {
            id: "tc1".to_owned(),
            title: "read".to_owned(),
            kind: Some("read".to_owned()),
            status: ToolCallStatus::Completed,
            input: Some(json!({"path": "Cargo.toml", "offset": 1, "limit": 10})),
            output: Some("[workspace]\nresolver = \"2\"".to_owned()),
            images: Vec::new(),
        });
        state.items.push(TranscriptItem::Assistant {
            provider: "pi".to_owned(),
            model: Some("ai-router/gpt-6.1-sol".to_owned()),
            thinking: "Checking workspace".to_owned(),
            text: "## Workspace Summary\n\nEverything is configured cleanly.".to_owned(),
        });

        let ansi = render_state_to_ansi(&mut state, 110, 34);
        // Must NOT contain old cruft
        assert!(!ansi.contains("policy:ask"));
        assert!(!ansi.contains("Conversation"));
        assert!(!ansi.contains("Prompt ("));
        assert!(!ansi.contains("You ›"));
        assert!(!ansi.contains("[OK ]"));
        // Must contain Pi elements
        assert!(ansi.contains("Check Cargo.toml and run cargo --version"));
        assert!(ansi.contains("read "));
        assert!(ansi.contains("Cargo.toml"));
        assert!(ansi.contains("Thinking..."));
        assert!(ansi.contains("(ai-router) gpt-6.1-sol • high"));
        assert!(ansi.contains("↑26k ↓560 R20k CH43.5% $0.029 2.9%/872k (auto)"));

        // Optional visual snapshot dump when HUX_DUMP_SNAPSHOTS=<dir> is set.
        if let Ok(dir) = std::env::var("HUX_DUMP_SNAPSHOTS") {
            let dir = PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            let pi_compat = PiCompatRegistry::load(&hux_core::PiCompatConfig::default(), Path::new("."));
            let mut conv = AppState::with_cwd(
                PathBuf::from("/srv/dev/worktrees/hux/t3-f7e94a09-d25ae0630aa36a60"),
                "pi".to_owned(),
                Some("ai-router/gpt-6.1-sol".to_owned()),
                ApprovalMode::Ask,
                "demo-0001".to_owned(),
            );
            conv.git_branch = Some("t3/match-pi-ui-fidelity".to_owned());
            conv.thinking_level = ThinkingLevel::High;
            conv.hide_thinking = true;
            conv.quiet_startup = true;
            let _ = apply_theme_by_name(&mut conv, &pi_compat, "opencode");
            conv.telemetry.record(&UsageStats {
                input_tokens: Some(26_000),
                output_tokens: Some(560),
                cache_read_tokens: Some(20_000),
                cache_write_tokens: None,
                cost_usd: Some(0.029),
                context_tokens: Some(25_340),
                context_window: Some(872_000),
            });
            conv.items.push(TranscriptItem::User {
                text: "Check Cargo.toml and run cargo --version".to_owned(),
            });
            conv.items.push(TranscriptItem::Assistant {
                provider: "pi".to_owned(),
                model: Some("ai-router/gpt-6.1-sol".to_owned()),
                thinking: "I should read Cargo.toml and run cargo --version to inspect the workspace setup.".to_owned(),
                text: String::new(),
            });
            conv.items.push(TranscriptItem::Tool {
                id: "tc1".to_owned(),
                title: "read".to_owned(),
                kind: Some("read".to_owned()),
                status: ToolCallStatus::Completed,
                input: Some(json!({"path": "Cargo.toml", "offset": 1, "limit": 10})),
                output: Some("[workspace]\nmembers = [\n  \"crates/hux-core\",\n  \"crates/hux-tui\",\n]\nresolver = \"2\"".to_owned()),
                images: Vec::new(),
            });
            conv.items.push(TranscriptItem::Tool {
                id: "tc2".to_owned(),
                title: "bash".to_owned(),
                kind: Some("bash".to_owned()),
                status: ToolCallStatus::Completed,
                input: Some(json!({"command": "cargo --version"})),
                output: Some("cargo 1.86.0 (adf9b6ad1 2025-02-28)".to_owned()),
                images: Vec::new(),
            });
            conv.items.push(TranscriptItem::Assistant {
                provider: "pi".to_owned(),
                model: Some("ai-router/gpt-6.1-sol".to_owned()),
                thinking: "Everything looks good. Let me summarize clearly.".to_owned(),
                text: "## Workspace Summary\n\nEverything is configured cleanly:\n\n- **Cargo**: `cargo 1.86.0`\n- **Workspace**: resolver `2` with `hux-core` and `hux-tui`\n\n```rust\nfn main() {\n    println!(\"hello from hux\");\n}\n```".to_owned(),
            });
            let _ = std::fs::write(
                dir.join("hux-conv-collapsed.ansi"),
                render_state_to_ansi(&mut conv, 110, 44),
            );

            conv.hide_thinking = false;
            conv.expand_tools = true;
            conv.set_notice("Tool output: expanded");
            let _ = std::fs::write(
                dir.join("hux-conv-expanded.ansi"),
                render_state_to_ansi(&mut conv, 110, 44),
            );

            let mut banner = AppState::with_cwd(
                PathBuf::from("/srv/dev/worktrees/hux/t3-f7e94a09-d25ae0630aa36a60"),
                "pi".to_owned(),
                Some("ai-router/gpt-6.1-sol".to_owned()),
                ApprovalMode::Ask,
                "demo-0002".to_owned(),
            );
            banner.git_branch = Some("t3/match-pi-ui-fidelity".to_owned());
            banner.thinking_level = ThinkingLevel::High;
            banner.quiet_startup = false;
            banner.resources.skill_names = vec![
                "diagnose-crash".to_owned(),
                "omarchy".to_owned(),
                "omarchy-app".to_owned(),
                "sentry-cli".to_owned(),
            ];
            let _ = std::fs::write(
                dir.join("hux-startup-banner.ansi"),
                render_state_to_ansi(&mut banner, 110, 30),
            );
        }
    }

    #[tokio::test]
    async fn pasted_images_are_sent_with_the_prompt_that_references_them() {
        use hux_core::driver::{PromptDispatch, PromptImage};
        use std::sync::Mutex as StdMutex;

        type Sent = (String, Vec<(String, String)>);
        struct ImageSession {
            sent: Arc<StdMutex<Vec<Sent>>>,
        }
        #[async_trait]
        impl DriverSession for ImageSession {
            fn provider_name(&self) -> &'static str {
                "pi"
            }
            fn native_session_id(&self) -> Option<String> {
                None
            }
            fn current_model(&self) -> Option<String> {
                None
            }
            fn capabilities(&self) -> DriverCapabilities {
                DriverCapabilities::default()
            }
            async fn send_prompt(&self, prompt: &str) -> Result<()> {
                self.sent
                    .lock()
                    .unwrap()
                    .push((prompt.to_owned(), Vec::new()));
                Ok(())
            }
            async fn dispatch_registered_with_images(
                &self,
                prompt: &str,
                images: &[PromptImage<'_>],
                _registration: Option<tokio::sync::watch::Receiver<u64>>,
            ) -> Result<PromptDispatch> {
                let images = images
                    .iter()
                    .map(|i| (i.data.to_owned(), i.mime_type.to_owned()))
                    .collect();
                self.sent.lock().unwrap().push((prompt.to_owned(), images));
                Ok(PromptDispatch::Sent)
            }
            async fn interrupt(&self) -> Result<()> {
                Ok(())
            }
            async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<()> {
                Ok(())
            }
            async fn set_model(&self, _: &str) -> Result<()> {
                Ok(())
            }
            async fn close(&self) -> Result<()> {
                Ok(())
            }
        }

        let config = Config::default();
        let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("Images", "pi", None, "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let (_tx, rx) = mpsc::unbounded_channel();
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            None,
            ApprovalMode::Ask,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
            driver: Arc::new(ImageSession {
                sent: Arc::clone(&sent),
            }),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };
        let image = |tag: &str| ImageAttachment {
            data: tag.to_owned(),
            mime_type: "image/png".to_owned(),
            path: None,
        };
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        // Two pastes; the user deletes the first marker before sending.
        let m1 = state.attach_draft_image(image("one"));
        let m2 = state.attach_draft_image(image("two"));
        assert_eq!((m1.as_str(), m2.as_str()), ("[image #1]", "[image #2]"));
        state.editor.set_text(format!("what is in {m2}?"));

        // While a turn is running the draft and its images are kept.
        state.streaming = true;
        handle_key_event(
            enter,
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.editor.text, "what is in [image #2]?");
        assert_eq!(state.draft_images.len(), 2);
        assert!(sent.lock().unwrap().is_empty());

        state.streaming = false;
        handle_key_event(
            enter,
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let sent = sent.lock().unwrap().clone();
        assert_eq!(
            sent,
            vec![(
                "what is in [image #2]?".to_owned(),
                vec![("two".to_owned(), "image/png".to_owned())]
            )]
        );
        assert!(state.draft_images.is_empty());
        assert_eq!(state.attach_draft_image(image("three")), "[image #1]");
        // A saved paste is referenced by its path, which stays in history.
        let saved = ImageAttachment {
            path: Some("/tmp/pastes/paste-1.png".to_owned()),
            ..image("saved")
        };
        assert_eq!(state.attach_draft_image(saved), "/tmp/pastes/paste-1.png");
        assert!(state.draft_references_images("see /tmp/pastes/paste-1.png"));
        state.clear_draft_images();

        // Ctrl+C clearing the draft drops its attachments.
        state.editor.set_text("[image #1]".to_owned());
        handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.draft_images.is_empty());
    }

    #[tokio::test]
    async fn pi_hotkeys_ctrl_c_ctrl_d_ctrl_t_ctrl_o_and_settings_behave_like_pi() {
        let config = Config::default();
        let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("Test", "pi", Some("ai-router/gpt-6.1-sol"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let (_tx, rx) = mpsc::unbounded_channel();

        let driver = Arc::new(ModelStubSession {
            provider: "pi".to_owned(),
            model: Mutex::new(Some("ai-router/gpt-6.1-sol".to_owned())),
            thinking: Mutex::new(ThinkingLevel::High),
            approval: Mutex::new(ApprovalMode::Ask),
            models: Vec::new(),
        });

        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            sid.clone(),
        );
        state.items.push(TranscriptItem::User {
            text: "hi".to_owned(),
        });

        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
            driver,
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };

        // Ctrl+J inserts a newline in multiline editor
        state.editor.set_text("line1".to_owned());
        let quit = handle_key_event(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!quit);
        assert_eq!(state.editor.text, "line1\n");

        // Ctrl+C when editor non-empty clears editor instead of exiting
        let quit = handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!quit);
        assert!(state.editor.is_empty());

        // First Ctrl+C when empty arms exit notice; second exits
        let quit1 = handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!quit1);
        assert_eq!(
            state.transient_notice.as_deref(),
            Some("Press Ctrl+C again to exit")
        );
        let quit2 = handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(quit2);

        // Ctrl+D deletes forward when editor non-empty, exits when empty
        state.editor.set_text("ab".to_owned());
        state.editor.cursor = 0;
        let quit_d1 = handle_key_event(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!quit_d1);
        assert_eq!(state.editor.text, "b");
        state.editor.clear();
        let quit_d2 = handle_key_event(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(quit_d2);

        // Ctrl+T toggles hide_thinking; Ctrl+O toggles expand_tools
        assert!(!state.hide_thinking);
        handle_key_event(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.hide_thinking);

        assert!(!state.expand_tools);
        handle_key_event(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.expand_tools);

        // ANSI-styled Pi extension status badges render cleanly without leaking raw escapes
        state.status_badges.insert(
            "mode".to_owned(),
            "\x1b[38;2;127;216;143mbuild\x1b[39m".to_owned(),
        );
        let ansi = render_state_to_ansi(&mut state, 100, 24);
        assert!(ansi.contains("build"));
        assert!(!ansi.contains("build72k"));

        // Pasting a screenshot path does not open slash autocomplete and submits as prompt
        handle_paste_event(
            "/home/user/dl/screenshots/shot.png\n",
            Path::new("/tmp"),
            &store,
            &mut state,
        );
        assert_eq!(state.editor.text, "/home/user/dl/screenshots/shot.png");
        assert!(!state.autocomplete.is_visible());
        assert_eq!(parse_slash_command(&state.editor.text), None);

        // Mouse drag selection extracts text and arms the Copied! badge
        let now = Instant::now();
        state.items.push(TranscriptItem::User {
            text: "hello selectable world".to_owned(),
        });
        let _ = render_state_to_ansi(&mut state, 100, 24);
        let row = (0..state.screen.area.height)
            .find(|&r| {
                let mut line = String::new();
                for c in 0..state.screen.area.width {
                    line.push_str(state.screen.buffer[(c, r)].symbol());
                }
                line.contains("selectable")
            })
            .expect("rendered user line");
        let start_col = (0..state.screen.area.width)
            .find(|&c| {
                let mut s = String::new();
                for x in c..(c + 10).min(state.screen.area.width) {
                    s.push_str(state.screen.buffer[(x, row)].symbol());
                }
                s == "selectable"
            })
            .expect("selectable column");
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: start_col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &mut state,
            now,
        );
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: start_col + 9,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &mut state,
            now,
        );
        let copied = handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: start_col + 9,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &mut state,
            now,
        );
        assert_eq!(copied.as_deref(), Some("selectable"));
        assert!(state.is_copied_badge_visible(now));
    }

    #[test]
    fn inline_screenshot_renders_in_user_tool_and_markdown_with_viewport_clipping() {
        use crate::images::{ImagePresenter, ImageProtocol};
        use crate::selection::encode_base64;
        use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};
        use hux_core::ImageAttachment;

        let dir = std::env::temp_dir().join(format!("hux-tui-img-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let shot_path = dir.join("screenshot-2026-11-30_16-37-37-330224.png");
        let second_shot = dir.join("generated.png");

        let mut png_bytes = std::io::Cursor::new(Vec::new());
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_fn(400, 200, |x, y| Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]));
        DynamicImage::ImageRgba8(img)
            .write_to(&mut png_bytes, ImageFormat::Png)
            .unwrap();
        let png_bytes = png_bytes.into_inner();
        std::fs::write(&shot_path, &png_bytes).unwrap();
        std::fs::write(&second_shot, &png_bytes).unwrap();

        let mut state = AppState::with_cwd(
            dir.clone(),
            "pi".to_owned(),
            Some("ai-router/claude-opus-5-5".to_owned()),
            ApprovalMode::Ask,
            "img-session".to_owned(),
        );
        state.quiet_startup = true;
        state.image_protocol = ImageProtocol::Kitty { direct_only: false };
        state.show_images = true;
        state.image_width_cells = 40;
        state.cell_metrics = CellMetrics {
            width_px: 10,
            height_px: 20,
        };

        // 1. User message with a screenshot path + matching read tool call (deduplicated when collapsed)
        state.items.push(TranscriptItem::User {
            text: format!("{} whats going on here?", shot_path.display()),
        });
        state.items.push(TranscriptItem::Tool {
            id: "tc-read".to_owned(),
            title: "read".to_owned(),
            kind: Some("read".to_owned()),
            status: ToolCallStatus::Completed,
            input: Some(json!({"path": shot_path.to_string_lossy()})),
            output: Some("Read image file [image/png]".to_owned()),
            images: vec![ImageAttachment {
                data: encode_base64(&png_bytes),
                mime_type: "image/png".to_owned(),
                path: None, // Pi supplies the path in the read input, not the image block.
            }],
        });

        let _ = render_state_to_ansi(&mut state, 100, 40);
        assert_eq!(state.frame_images.len(), 1);
        let p = &state.frame_images[0];
        assert_eq!(p.cols, 40);
        assert_eq!(p.total_rows, 10);
        assert!(p.screen_rect.bottom() <= state.screen.transcript_inner.bottom());

        // Kitty presenter emits valid APC sequence for the rendered placement.
        let mut kitty_out = Vec::new();
        let mut presenter = ImagePresenter::new(state.image_protocol);
        presenter
            .sync_placements(&mut kitty_out, &state.frame_images, &mut state.image_cache)
            .unwrap();
        let kitty_str = String::from_utf8(kitty_out).unwrap();
        assert!(kitty_str.contains("\x1b_Ga=t,f=100,i=1,q=2"));
        assert!(kitty_str.contains("a=p,i=1,p=1,c=40,C=1,q=2"));

        // 2. Second tool call returning an unrelated embedded image renders inline too,
        // and falls back to `[Image: ...]` when show_images is disabled.
        state.items.push(TranscriptItem::Tool {
            id: "tc-gen".to_owned(),
            title: "codemode".to_owned(),
            kind: Some("codemode".to_owned()),
            status: ToolCallStatus::Completed,
            input: None,
            output: Some("Generated chart".to_owned()),
            images: vec![ImageAttachment {
                data: encode_base64(&png_bytes),
                mime_type: "image/png".to_owned(),
                path: Some("chart.png".to_owned()),
            }],
        });
        let _ = render_state_to_ansi(&mut state, 100, 50);
        assert_eq!(state.frame_images.len(), 2);

        // 3. Markdown inline local image in assistant response renders between paragraphs.
        state.items.push(TranscriptItem::Assistant {
            provider: "pi".to_owned(),
            model: Some("ai-router/claude-opus-5-5".to_owned()),
            thinking: String::new(),
            text: format!("Before image\n\n![result]({})\n\nAfter image", second_shot.display()),
        });
        let _ = render_state_to_ansi(&mut state, 100, 60);
        assert_eq!(state.frame_images.len(), 3);
        for placement in &state.frame_images {
            assert!(placement.screen_rect.top() >= state.screen.transcript_inner.top());
            assert!(placement.screen_rect.bottom() <= state.screen.transcript_inner.bottom());
        }

        // 4. Short viewport clips images cleanly without overflowing into editor/footer.
        let _ = render_state_to_ansi(&mut state, 100, 18);
        for placement in &state.frame_images {
            assert!(placement.screen_rect.top() >= state.screen.transcript_inner.top());
            assert!(placement.screen_rect.bottom() <= state.screen.transcript_inner.bottom());
        }

        // 5. Turning show_images off clears frame_images and emits `[Image: ...]` text fallback.
        state.show_images = false;
        let fallback_ansi = render_state_to_ansi(&mut state, 100, 50);
        assert_eq!(state.frame_images, Vec::new());
        assert!(fallback_ansi.contains("[Image: chart.png (image/png 400x200)]"));
        // A path in a user prompt isn't a displayed image in a text-only pane.
        state.show_images = true;
        state.image_protocol = ImageProtocol::None;
        let fallback = render_state_to_ansi(&mut state, 100, 50);
        assert!(fallback.contains("[Image: screenshot-2026-11-30_16-37-37-330224.png"));
        assert_eq!(state.frame_images, Vec::new());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handoff_to_model_provider_combo_via_slash_and_picker() {
        use std::sync::Mutex as StdMutex;

        struct RecordingSession {
            provider: String,
            model: Option<String>,
            thinking: Option<ThinkingLevel>,
            prompts: Arc<StdMutex<Vec<String>>>,
        }

        #[async_trait]
        impl DriverSession for RecordingSession {
            fn provider_name(&self) -> &str {
                &self.provider
            }
            fn native_session_id(&self) -> Option<String> {
                Some(format!("native-{}", self.provider))
            }
            fn current_model(&self) -> Option<String> {
                self.model.clone()
            }
            fn current_thinking_level(&self) -> Option<ThinkingLevel> {
                self.thinking
            }
            fn capabilities(&self) -> DriverCapabilities {
                DriverCapabilities::default()
            }
            async fn send_prompt(&self, prompt: &str) -> Result<()> {
                self.prompts.lock().unwrap().push(prompt.to_owned());
                Ok(())
            }
            async fn interrupt(&self) -> Result<()> {
                Ok(())
            }
            async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<()> {
                Ok(())
            }
            async fn set_model(&self, _: &str) -> Result<()> {
                Ok(())
            }
            async fn close(&self) -> Result<()> {
                Ok(())
            }
        }

        type RecordedStart = (String, Option<String>, Option<ThinkingLevel>, bool);

        struct RecordingFactory {
            starts: Arc<StdMutex<Vec<RecordedStart>>>,
            prompts: Arc<StdMutex<Vec<String>>>,
        }

        #[async_trait]
        impl DriverFactory for RecordingFactory {
            async fn start(
                &self,
                provider_name: &str,
                _provider_cfg: &hux_core::ProviderConfig,
                opts: SessionStartOptions,
            ) -> Result<(
                Arc<dyn DriverSession>,
                mpsc::UnboundedReceiver<RuntimeEvent>,
            )> {
                self.starts.lock().unwrap().push((
                    provider_name.to_owned(),
                    opts.model.clone(),
                    opts.thinking_level,
                    opts.require_model,
                ));
                let (_tx, rx) = mpsc::unbounded_channel();
                Ok((
                    Arc::new(RecordingSession {
                        provider: provider_name.to_owned(),
                        model: opts.model,
                        thinking: opts.thinking_level,
                        prompts: Arc::clone(&self.prompts),
                    }),
                    rx,
                ))
            }
        }

        let mut config = Config::default();
        config.defaults.ranking = vec![
            hux_core::RankedProvider {
                provider: "pi".to_owned(),
                model: Some("ai-router/claude-opus-5-5".to_owned()),
                effort: Some("medium".to_owned()),
            },
            hux_core::RankedProvider {
                provider: "codex".to_owned(),
                model: Some("gpt-5.4".to_owned()),
                effort: Some("high".to_owned()),
            },
        ];

        let starts = Arc::new(StdMutex::new(Vec::new()));
        let prompts = Arc::new(StdMutex::new(Vec::new()));
        let factory: Arc<dyn DriverFactory> = Arc::new(RecordingFactory {
            starts: Arc::clone(&starts),
            prompts: Arc::clone(&prompts),
        });

        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session(
                "Combo Handoff",
                "pi",
                Some("ai-router/claude-opus-5-5"),
                "/tmp",
                None,
            )
            .unwrap();
        store
            .append_message(
                &rec.id,
                "user",
                "Remember token ORBIT-77",
                "pi",
                Some("ai-router/claude-opus-5-5"),
            )
            .unwrap();
        store
            .append_message(
                &rec.id,
                "assistant",
                "Noted ORBIT-77.",
                "pi",
                Some("ai-router/claude-opus-5-5"),
            )
            .unwrap();
        let mut sid = rec.id.clone();

        let (_tx, rx) = mpsc::unbounded_channel();
        let initial_driver: Arc<dyn DriverSession> = Arc::new(RecordingSession {
            provider: "pi".to_owned(),
            model: Some("ai-router/claude-opus-5-5".to_owned()),
            thinking: Some(ThinkingLevel::Medium),
            prompts: Arc::clone(&prompts),
        });

        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/claude-opus-5-5".to_owned()),
            ApprovalMode::Ask,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
            driver: initial_driver,
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };

        // 1. Direct `/handoff codex:gpt-5.4 high` hands off to provider+model+effort combo.
        handle_slash_command(
            SlashCommand::Handoff(Some("codex:gpt-5.4 high".to_owned())),
            "/handoff codex:gpt-5.4 high",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();

        assert_eq!(sid, rec.id);
        assert_eq!(state.provider, "codex");
        assert_eq!(state.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(state.thinking_level, ThinkingLevel::High);
        assert!(runtime.pending_handoff.as_deref().unwrap().contains("ORBIT-77"));
        assert!(
            state.items.iter().any(|i| matches!(
                i,
                TranscriptItem::System { text, .. }
                    if text.contains("Handed off transcript to 'codex (gpt-5.4) [high]'")
            )),
            "expected combo handoff notice in transcript"
        );
        {
            let recorded = starts.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(
                recorded[0],
                (
                    "codex".to_owned(),
                    Some("gpt-5.4".to_owned()),
                    Some(ThinkingLevel::High),
                    true
                )
            );
        }

        // Next prompt delivers `<hux_handoff>` with prior transcript to the handed-off session.
        submit_prompt_text(
            "what was the token?",
            "what was the token?",
            &config,
            &factory,
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        state.streaming = false;
        assert!(prompts.lock().unwrap()[0].contains("<hux_handoff"));
        assert!(prompts.lock().unwrap()[0].contains("ORBIT-77"));

        // 2. Bare `/handoff` opens picker containing ranked combos, and custom `<provider> <model>` works on Enter!
        handle_slash_command(
            SlashCommand::Handoff(None),
            "/handoff",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        let picker = state.picker.as_ref().expect("handoff picker opened");
        assert_eq!(picker.kind, PickerKind::Handoff);
        assert!(
            picker
                .filtered
                .iter()
                .any(|f| f.item.value == "pi:ai-router/claude-opus-5-5 medium")
        );

        // Type custom uncached combo `"claude claude-opus-4-6"` inside picker and press Enter.
        for ch in "claude claude-opus-4-6".chars() {
            handle_key_event(
                KeyEvent::from(KeyCode::Char(ch)),
                &config,
                &factory,
                &store,
                Path::new("/tmp"),
                &mut sid,
                &mut state,
                &mut runtime,
            )
            .await
            .unwrap();
        }
        assert_eq!(state.picker.as_ref().unwrap().filtered.len(), 0);
        let ansi = render_state_to_ansi(&mut state, 100, 24);
        assert!(ansi.contains("Press Enter to hand off to: claude claude-opus-4-6"));

        handle_key_event(
            KeyEvent::from(KeyCode::Enter),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();

        assert!(state.picker.is_none());
        assert_eq!(state.provider, "claude");
        assert_eq!(state.model.as_deref(), Some("claude-opus-4-6"));
        assert!(
            runtime
                .pending_handoff
                .as_deref()
                .unwrap()
                .contains("ORBIT-77")
        );

        // 3. `/model <provider>:<model>` from the unified catalog hands off across providers.
        runtime.pending_handoff = None;
        let starts_before = starts.lock().unwrap().len();
        handle_slash_command(
            SlashCommand::Model(Some("codex:gpt-5.4".to_owned())),
            "/model codex:gpt-5.4",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(sid, rec.id);
        assert_eq!(state.provider, "codex");
        assert_eq!(state.model.as_deref(), Some("gpt-5.4"));
        assert!(
            runtime
                .pending_handoff
                .as_deref()
                .unwrap()
                .contains("ORBIT-77")
        );
        let recorded = starts.lock().unwrap();
        assert!(
            recorded[starts_before..]
                .iter()
                .any(|(p, m, _, require)| p == "codex"
                    && m.as_deref() == Some("gpt-5.4")
                    && *require)
        );
    }

    #[test]
    fn model_picker_subtitle_reports_pending_and_failed_providers() {
        let mut failed = std::collections::BTreeSet::new();
        assert!(!model_picker_subtitle(0, &failed).contains("unavailable"));
        assert!(model_picker_subtitle(2, &failed).contains("discovering 2 provider(s)"));
        failed.insert("gemini".to_owned());
        assert!(model_picker_subtitle(0, &failed).ends_with("unavailable: gemini"));
    }

    #[test]
    fn split_provider_model_only_splits_configured_providers() {
        let config = Config::default();
        assert_eq!(
            split_provider_model(&config, "claude:opus"),
            Some(("claude", "opus"))
        );
        assert_eq!(split_provider_model(&config, "ai-router/gpt-6.1-sol"), None);
        assert_eq!(split_provider_model(&config, "qwen:7b"), None);
        assert_eq!(split_provider_model(&config, "auto:x"), None);
    }

    #[test]
    fn model_picker_items_strip_auto_prefix_and_mark_child_model_active() {
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "auto".to_owned(),
            Some("pi:ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            "sid".to_owned(),
        );
        state.cached_models = vec![ModelInfo {
            id: "ai-router/gpt-6.1-sol".to_owned(),
            name: "GPT-6.1 Sol".to_owned(),
            provider: Some("ai-router".to_owned()),
            context_window: None,
            supports_reasoning: None,
        }];
        state.provider_models.insert(
            "claude".to_owned(),
            vec![ModelInfo {
                id: "opus".to_owned(),
                name: "Opus".to_owned(),
                provider: None,
                context_window: None,
                supports_reasoning: None,
            }],
        );
        let health = |name: &str| hux_core::ProviderHealth {
            name: name.to_owned(),
            driver: "x".to_owned(),
            binary: name.to_owned(),
            installed: true,
            resolved_path: None,
            description: None,
        };
        state.cached_providers = vec![health("pi"), health("claude"), health("auto")];
        let items = model_picker_items(&state);
        assert_eq!(items[0].value, "pi:ai-router/gpt-6.1-sol");
        assert!(items[0].is_active);
        assert!(items.iter().any(|i| i.value == "claude:opus"));
        state.hidden_models = vec!["pi:ai-router/gpt-6.1-sol".into()];
        assert_eq!(model_picker_items(&state).len(), 1);
        assert_eq!(model_picker_items(&state)[0].value, "claude:opus");
        assert_eq!(state.cached_models.len(), 1);
    }

    #[tokio::test]
    async fn pi_native_followup_is_restored_to_editor_on_escape() {
        let script = r#"
import json, sys

model = {'id': 'opus', 'provider': 'ai-router'}
followups = []
steering = []
order = []

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'tui-esc', 'thinkingLevel': 'medium'}})
    elif cmd == 'follow_up':
        followups.append(m['message'])
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'disposition': 'queued'}})
    elif cmd == 'clear_queue':
        order.append('clear_queue')
        data = {'steering': list(steering), 'followUp': list(followups)}
        steering.clear()
        followups.clear()
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': data})
    elif cmd == 'abort':
        order.append('abort')
        assert order == ['clear_queue', 'abort'], order
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_settled', 'aborted': True})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;
        let mut config = Config::default();
        config.pi_compat.enabled = false;
        config.providers.get_mut("pi").unwrap().command =
            vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
        let factory: Arc<dyn DriverFactory> = Arc::new(hux_drivers::DefaultDriverFactory::default());
        let mut start_opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        start_opts.emit_unsolicited_events = true;
        let pi_compat = PiCompatRegistry::load(&config.pi_compat, Path::new("/tmp"));
        let StartedSession {
            driver,
            events: events_rx,
            bridge,
            bridge_events: bridge_rx,
            kind,
        } = start_selected(&config, &factory, &pi_compat, start_opts)
            .await
            .unwrap();
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("test", "pi", Some("ai-router/opus"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/opus".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        state.streaming = true;
        let mut runtime = ActiveRuntime {
            driver,
            driver_kind: kind,
            events_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            assistant_buf: String::new(),
            pending_handoff: None,
            pi_compat,
            bridge,
            bridge_rx,
            provider_commands: Vec::new(),
            bash_abort_tx: None,
            prompt_rx: None,
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
        };

        // Queue a follow-up natively via Alt+Enter while streaming.
        state.editor.set_text("preserve my follow-up".to_owned());
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.editor.is_empty());
        assert!(
            state.queued_followups.is_empty(),
            "native follow_up should not duplicate locally"
        );

        // Press Escape to abort streaming: Pi's clear_queue must return the follow-up into the editor.
        handle_key_event(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.editor.text, "preserve my follow-up");
        let _ = runtime.driver.close().await;
    }

    #[tokio::test]
    async fn pi_tui_split_response_between_agent_end_and_settled_stays_streaming_until_settled() {
        let script = r#"
import json, sys

model = {'id': 'opus', 'provider': 'ai-router'}

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'tui-split', 'thinkingLevel': 'medium'}})
    elif cmd == 'prompt':
        if m['message'] == 'first':
            # Emit provisional agent_end BEFORE the disposition response, and hold
            # agent_settled until a steer arrives (proving the TUI stayed streaming).
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'PART1'}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
        else:
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f"NEXT:{m['message']}"}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'agent_settled', 'aborted': False})
    elif cmd == 'steer':
        emit({'type': 'response', 'id': m['id'], 'command': 'steer', 'success': True, 'data': {'disposition': 'queued'}})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f"+STEER:{m['message']}"}})
        emit({'type': 'agent_settled', 'aborted': False})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;
        let mut config = Config::default();
        config.pi_compat.enabled = false;
        config.providers.get_mut("pi").unwrap().command =
            vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
        let factory: Arc<dyn DriverFactory> =
            Arc::new(hux_drivers::DefaultDriverFactory::default());
        let mut start_opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        start_opts.emit_unsolicited_events = true;
        let pi_compat = PiCompatRegistry::load(&config.pi_compat, Path::new("/tmp"));
        let StartedSession {
            driver,
            events: events_rx,
            bridge,
            bridge_events: bridge_rx,
            kind,
        } = start_selected(&config, &factory, &pi_compat, start_opts)
            .await
            .unwrap();
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("test", "pi", Some("ai-router/opus"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/opus".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            driver,
            driver_kind: kind,
            events_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            assistant_buf: String::new(),
            pending_handoff: None,
            pi_compat,
            bridge,
            bridge_rx,
            provider_commands: Vec::new(),
            bash_abort_tx: None,
            prompt_rx: None,
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
        };

        submit_prompt_text(
            "first",
            "first",
            &config,
            &factory,
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        if let Some(rx) = runtime.prompt_rx.take() {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), rx)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                hux_core::driver::PromptDispatch::Sent
            );
        }
        // Drain all events emitted up to the disposition response.
        tokio::time::sleep(Duration::from_millis(40)).await;
        while let Ok(evt) = runtime.events_rx.try_recv() {
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        assert!(
            state.streaming,
            "provisional agent_end before disposition response must not mark TUI idle"
        );
        assert_eq!(runtime.assistant_buf, "PART1");

        // Follow-up input before agent_settled must steer the active run rather than starting a new prompt.
        state.editor.set_text("finish-up".to_owned());
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();

        let mut saw_completed = false;
        while !saw_completed {
            let evt = tokio::time::timeout(Duration::from_secs(5), runtime.events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            saw_completed = matches!(evt, RuntimeEvent::TurnCompleted { .. });
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        assert!(!state.streaming);
        assert_eq!(
            state.last_assistant_text(),
            Some("PART1+STEER:finish-up")
        );

        // Next turn after settlement runs normally.
        submit_prompt_text(
            "second",
            "second",
            &config,
            &factory,
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        if let Some(rx) = runtime.prompt_rx.take() {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), rx)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                hux_core::driver::PromptDispatch::Sent
            );
        }
        let mut saw_second = false;
        while !saw_second {
            let evt = tokio::time::timeout(Duration::from_secs(5), runtime.events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            saw_second = matches!(evt, RuntimeEvent::TurnCompleted { .. });
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        assert_eq!(state.last_assistant_text(), Some("NEXT:second"));
        let _ = runtime.driver.close().await;
    }

    #[tokio::test]
    async fn pi_tui_escape_cancels_pending_dispatch_before_send() {
        let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = r#"
import json, socket, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}
bg_port = PORT

def emit(x):
    print(json.dumps(x), flush=True)

def start_bg():
    time.sleep(0.02)
    emit({'type': 'agent_start'})
    s = socket.create_connection(('127.0.0.1', bg_port))
    s.close()

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'tui-cancel-pending', 'thinkingLevel': 'medium'}})
        threading.Thread(target=start_bg, daemon=True).start()
    elif cmd == 'clear_queue':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'steering': [], 'followUp': []}})
    elif cmd == 'abort':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'aborted'}]})
    elif cmd == 'prompt':
        raise AssertionError(f"cancelled prompt must never be sent: {m}")
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
        .replace("PORT", &bg_started.local_addr().unwrap().port().to_string());

        let mut config = Config::default();
        config.pi_compat.enabled = false;
        config.providers.get_mut("pi").unwrap().command =
            vec!["python3".into(), "-u".into(), "-c".into(), script];
        let factory: Arc<dyn DriverFactory> =
            Arc::new(hux_drivers::DefaultDriverFactory::default());
        let mut start_opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        start_opts.emit_unsolicited_events = true;
        let pi_compat = PiCompatRegistry::load(&config.pi_compat, Path::new("/tmp"));
        let StartedSession {
            driver,
            events: events_rx,
            bridge,
            bridge_events: bridge_rx,
            kind,
        } = start_selected(&config, &factory, &pi_compat, start_opts)
            .await
            .unwrap();
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("test", "pi", Some("ai-router/opus"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/opus".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            driver,
            driver_kind: kind,
            events_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            assistant_buf: String::new(),
            pending_handoff: None,
            pi_compat,
            bridge,
            bridge_rx,
            provider_commands: Vec::new(),
            bash_abort_tx: None,
            prompt_rx: None,
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
        };

        // Wait for the legacy background run to start.
        let (_conn, _) = tokio::time::timeout(Duration::from_secs(5), bg_started.accept())
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Submit a prompt while the legacy background run is active; dispatch must pause waiting for idle.
        submit_prompt_text(
            "must-not-run",
            "must-not-run",
            &config,
            &factory,
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(
            runtime.prompt_rx.is_some(),
            "dispatch must wait asynchronously while legacy background work is running"
        );

        // Press Escape to cancel before the background run finishes.
        handle_key_event(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();

        let dispatch = tokio::time::timeout(Duration::from_secs(5), runtime.prompt_rx.take().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dispatch, hux_core::driver::PromptDispatch::CancelledBeforeSend);

        // Give Pi a moment to verify the cancelled prompt was never written to stdin.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = runtime.driver.close().await;
    }

    #[tokio::test]
    async fn pi_tui_pending_prompt_stays_streaming_after_legacy_background_completes() {
        let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let release_bg = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let steer_seen = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = r#"
import json, socket, sys, threading

model = {'id': 'opus', 'provider': 'ai-router'}
bg_port = BG_PORT
release_port = RELEASE_PORT
steer_port = STEER_PORT
prompt_count = 0

def emit(x):
    print(json.dumps(x), flush=True)

def run_bg():
    emit({'type': 'agent_start'})
    emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'BG_OUTPUT'}})
    s = socket.create_connection(('127.0.0.1', bg_port))
    s.close()
    # Block until test releases the background run.
    s2 = socket.create_connection(('127.0.0.1', release_port))
    s2.recv(1)
    s2.close()
    emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'tui-bg-keep-streaming', 'thinkingLevel': 'medium'}})
        threading.Thread(target=run_bg, daemon=True).start()
    elif cmd == 'prompt':
        prompt_count += 1
        assert prompt_count == 1, f"unexpected second prompt while streaming: {m}"
        assert 'streamingBehavior' not in m, f"legacy prompt must wait for idle: {m}"
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'REQ_OPEN'}})
    elif cmd == 'steer':
        assert m.get('message') == 'steer-now', f"unexpected steer payload: {m}"
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        s = socket.create_connection(('127.0.0.1', steer_port))
        s.close()
    elif cmd == 'clear_queue':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'steering': [], 'followUp': []}})
    elif cmd == 'abort':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'aborted'}]})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
        .replace("BG_PORT", &bg_started.local_addr().unwrap().port().to_string())
        .replace(
            "RELEASE_PORT",
            &release_bg.local_addr().unwrap().port().to_string(),
        )
        .replace(
            "STEER_PORT",
            &steer_seen.local_addr().unwrap().port().to_string(),
        );

        let mut config = Config::default();
        config.pi_compat.enabled = false;
        config.providers.get_mut("pi").unwrap().command =
            vec!["python3".into(), "-u".into(), "-c".into(), script];
        let factory: Arc<dyn DriverFactory> =
            Arc::new(hux_drivers::DefaultDriverFactory::default());
        let mut start_opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        start_opts.emit_unsolicited_events = true;
        let pi_compat = PiCompatRegistry::load(&config.pi_compat, Path::new("/tmp"));
        let StartedSession {
            driver,
            events: events_rx,
            bridge,
            bridge_events: bridge_rx,
            kind,
        } = start_selected(&config, &factory, &pi_compat, start_opts)
            .await
            .unwrap();
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("test", "pi", Some("ai-router/opus"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/opus".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            driver,
            driver_kind: kind,
            events_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            assistant_buf: String::new(),
            pending_handoff: None,
            pi_compat,
            bridge,
            bridge_rx,
            provider_commands: Vec::new(),
            bash_abort_tx: None,
            prompt_rx: None,
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
        };

        // Wait for the legacy background run to start and hold it open.
        let (_conn, _) = tokio::time::timeout(Duration::from_secs(5), bg_started.accept())
            .await
            .unwrap()
            .unwrap();
        let (release_conn, _) = tokio::time::timeout(Duration::from_secs(5), release_bg.accept())
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Submit the user prompt while the legacy background run is active.
        submit_prompt_text(
            "user-request",
            "user-request",
            &config,
            &factory,
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(state.streaming);
        assert!(runtime.prompt_rx.is_some());

        // Let the legacy background run finish without pressing Escape.
        drop(release_conn);

        // Wait for the user prompt to be delivered once the background run finishes.
        let dispatch = tokio::time::timeout(Duration::from_secs(5), runtime.prompt_rx.take().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dispatch, hux_core::driver::PromptDispatch::Sent);

        // Drain runtime events until the requested run's REQ_OPEN chunk arrives;
        // the preceding background run's completion must NOT have cleared `state.streaming`.
        let mut saw_req_open = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_req_open {
            let evt = tokio::time::timeout_at(deadline, runtime.events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let RuntimeEvent::TextDelta { text: ref d } = evt
                && d.contains("REQ_OPEN")
            {
                saw_req_open = true;
            }
            handle_runtime_event(evt, DialogOrigin::Driver, &mut state, &mut runtime, &store, &sid);
            assert!(
                state.streaming,
                "preceding background completion must not clear streaming for the requested run"
            );
        }

        // Pressing Enter must steer the open requested run rather than submitting a second prompt.
        state.editor.set_text("steer-now".to_owned());
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        let (_steer_conn, _) = tokio::time::timeout(Duration::from_secs(5), steer_seen.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.queued_steering, vec!["steer-now".to_owned()]);
        assert!(state.streaming);

        // Pressing Escape must abort the open requested run and transition to idle.
        handle_key_event(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        let abort_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while state.streaming {
            let evt = tokio::time::timeout_at(abort_deadline, runtime.events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            handle_runtime_event(evt, DialogOrigin::Driver, &mut state, &mut runtime, &store, &sid);
        }
        assert!(!state.streaming);
        let _ = runtime.driver.close().await;
    }

    #[derive(Default)]
    struct TitleStub {
        prompts: Mutex<Vec<String>>,
        fail_refinement: Mutex<bool>,
    }
    #[async_trait::async_trait]
    impl DriverSession for TitleStub {
        fn provider_name(&self) -> &str {
            "pi"
        }
        fn native_session_id(&self) -> Option<String> {
            None
        }
        fn current_model(&self) -> Option<String> {
            Some("gpt-6.1-sol".to_owned())
        }
        fn capabilities(&self) -> hux_core::DriverCapabilities {
            hux_core::DriverCapabilities::default()
        }
        async fn send_prompt(&self, prompt: &str) -> Result<()> {
            self.prompts.lock().await.push(prompt.to_owned());
            Ok(())
        }
        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }
        async fn set_model(&self, _model: &str) -> Result<()> {
            Ok(())
        }
        async fn respond_approval(
            &self,
            _request_id: &str,
            _decision: ApprovalDecision,
        ) -> Result<()> {
            Ok(())
        }
        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    struct TitleFactory(Arc<TitleStub>);

    #[async_trait]
    impl DriverFactory for TitleFactory {
        async fn start(
            &self,
            _: &str,
            _: &ProviderConfig,
            opts: SessionStartOptions,
        ) -> Result<(
            Arc<dyn DriverSession>,
            mpsc::UnboundedReceiver<RuntimeEvent>,
        )> {
            assert!(opts.ephemeral);
            assert_eq!(opts.model.as_deref(), Some("small"));
            let (tx, rx) = mpsc::unbounded_channel();
            let first = self.0.prompts.lock().await.is_empty();
            tx.send(RuntimeEvent::TextDelta {
                text: if first {
                    "Inspect screenshot"
                } else {
                    "Fix clipped sidebar labels"
                }
                .into(),
            })
            .unwrap();
            tx.send(RuntimeEvent::TurnCompleted {
                stop_reason: if !first && *self.0.fail_refinement.lock().await {
                    StopReason::Error
                } else {
                    StopReason::EndTurn
                },
                usage: None,
            })
            .unwrap();
            Ok((self.0.clone(), rx))
        }
    }

    fn title_fixture() -> (
        SessionStore,
        String,
        AppState,
        ActiveRuntime,
        Arc<TitleStub>,
    ) {
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("TUI session", "pi", Some("gpt-6.1-sol"), "/tmp", None)
            .unwrap();
        let sid = rec.id.clone();

        let (_tx, rx) = mpsc::unbounded_channel();
        let driver = Arc::new(TitleStub::default());
        let mut config = Config::default();
        config.autotitle.provider = Some("pi".to_owned());
        config.autotitle.model = Some("small".into());
        config.autotitle.prompt = Some("Custom title instructions".into());
        let state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            sid.clone(),
        );
        let runtime = ActiveRuntime {
            driver: driver.clone(),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: vec![],
            driver_kind: Some(DriverKind::PiRpc),
            catalog: CatalogDiscovery::default(),
            title: TitleState::new(config, Arc::new(TitleFactory(driver.clone()))),
            journal: journal::TurnJournal::default(),
        };
        (store, sid, state, runtime, driver)
    }

    fn title_turn(
        store: &SessionStore,
        state: &mut AppState,
        runtime: &mut ActiveRuntime,
        user: &str,
    ) {
        let sid = state.session_id.clone();
        state.items.push(TranscriptItem::User { text: user.into() });
        maybe_trigger_autotitle(user, Path::new("/tmp"), store, &sid, state, runtime);
        for evt in [
            RuntimeEvent::ThinkingDelta {
                text: "private thinking".into(),
            },
            RuntimeEvent::TextDelta {
                text: "The screenshot shows clipped sidebar labels.".into(),
            },
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
        ] {
            handle_runtime_event(evt, DialogOrigin::Driver, state, runtime, store, &sid);
        }
    }

    fn journal_fixture() -> (
        std::path::PathBuf,
        SessionStore,
        String,
        AppState,
        ActiveRuntime,
    ) {
        let path = std::env::temp_dir().join(format!("hux-journal-{}.db", uuid::Uuid::new_v4()));
        let store = SessionStore::open(&path).unwrap();
        let sid = store
            .create_session("TUI session", "pi", Some("m"), "/tmp", None)
            .unwrap()
            .id;
        let (_mem, _sid, mut state, runtime, _driver) = title_fixture();
        state.session_id.clone_from(&sid);
        (path, store, sid, state, runtime)
    }

    fn start_user_turn(
        store: &SessionStore,
        sid: &str,
        state: &mut AppState,
        runtime: &mut ActiveRuntime,
        text: &str,
    ) {
        // Mirrors submit_prompt_with_images once the prompt is dispatched.
        state.items.push(TranscriptItem::User { text: text.into() });
        runtime.journal.begin(store, sid, "user", "pi", Some("m"));
        assert!(runtime.journal.record_message(store, "user", text));
        state.streaming = true;
    }

    fn tool_event(id: &str, status: ToolCallStatus, output: Option<&str>) -> RuntimeEvent {
        RuntimeEvent::ToolCall {
            id: id.into(),
            title: "bash".into(),
            kind: Some("execute".into()),
            status,
            input: Some(serde_json::json!({"command": "systemctl --user restart keeld"})),
            output: output.map(str::to_owned),
            images: vec![],
        }
    }

    #[tokio::test]
    async fn streamed_turn_survives_a_killed_pane_and_resumes_as_interrupted() {
        let (path, store, sid, mut state, mut runtime) = journal_fixture();
        start_user_turn(
            &store,
            &sid,
            &mut state,
            &mut runtime,
            "You can restart the daemon.",
        );
        for evt in [
            RuntimeEvent::TextDelta {
                text: "Restarting ".into(),
            },
            RuntimeEvent::TextDelta {
                text: "keeld now.".into(),
            },
            tool_event("t1", ToolCallStatus::InProgress, None),
            tool_event("t1", ToolCallStatus::Completed, Some("restarted")),
            RuntimeEvent::TextDelta {
                text: "Checking it came back".into(),
            },
        ] {
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        // The last text is still inside its checkpoint window when the pane dies.
        // The kill runs no destructors: whatever was committed is all there is.
        std::mem::forget(runtime);
        drop(store);

        let store = SessionStore::open(&path).unwrap();
        let rows = store.get_messages(&sid).unwrap();
        assert_eq!(rows.len(), 3, "tool updates must update one row: {rows:#?}");

        let (items, settled) = journal::restore_transcript(&store, &sid).unwrap();
        assert_eq!(settled, 1);
        assert!(
            matches!(&items[0], TranscriptItem::User { text } if text == "You can restart the daemon.")
        );
        assert!(
            matches!(&items[1], TranscriptItem::Assistant { text, .. } if text == "Restarting keeld now.")
        );
        match &items[2] {
            TranscriptItem::Tool {
                id,
                status,
                input,
                output,
                ..
            } => {
                assert_eq!(id, "t1");
                assert_eq!(*status, ToolCallStatus::Completed);
                assert_eq!(output.as_deref(), Some("restarted"));
                assert_eq!(
                    input.as_ref().unwrap()["command"],
                    "systemctl --user restart keeld"
                );
            }
            other => panic!("expected tool item, got {other:?}"),
        }
        assert!(matches!(&items[3],
            TranscriptItem::System { text, level: NoticeLevel::Warning } if text == journal::INTERRUPTED_NOTICE));
        assert_eq!(items.len(), 4);

        // Settled once; the marker stays on later resumes.
        let (again, settled_again) = journal::restore_transcript(&store, &sid).unwrap();
        assert_eq!(settled_again, 0);
        assert_eq!(again.len(), 4);

        // A fresh native session learns what already ran.
        let handoff = store.build_handoff_context(&sid, 16_000).unwrap();
        assert!(
            handoff.contains("systemctl --user restart keeld"),
            "{handoff}"
        );
        assert!(handoff.contains("restarted"), "{handoff}");
        assert!(handoff.contains("[TURN INTERRUPTED]"), "{handoff}");
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn checkpoint_saves_streaming_text_before_the_turn_ends() {
        let (path, store, sid, mut state, mut runtime) = journal_fixture();
        start_user_turn(&store, &sid, &mut state, &mut runtime, "hi");
        handle_runtime_event(
            RuntimeEvent::TextDelta {
                text: "partial reply".into(),
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &sid,
        );
        runtime.journal.maybe_flush(&store);
        assert_eq!(
            store.get_messages(&sid).unwrap().len(),
            1,
            "inside the window: not yet saved"
        );
        std::thread::sleep(journal::TEXT_CHECKPOINT);
        runtime.journal.maybe_flush(&store);
        let rows = store.get_messages(&sid).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].content, "partial reply");
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn completed_turn_saves_segments_once_without_interruption_notice() {
        let (path, store, sid, mut state, mut runtime) = journal_fixture();
        start_user_turn(&store, &sid, &mut state, &mut runtime, "run it");
        for evt in [
            RuntimeEvent::TextDelta {
                text: "Before.".into(),
            },
            tool_event("t1", ToolCallStatus::Completed, Some("ok")),
            RuntimeEvent::TextDelta {
                text: "After.".into(),
            },
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
        ] {
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        assert!(!runtime.journal.is_open());
        // A monitor wake after the turn gets its own background turn.
        for evt in [
            RuntimeEvent::BackgroundTurnStarted,
            RuntimeEvent::TextDelta {
                text: "Woke up.".into(),
            },
            RuntimeEvent::BackgroundTurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
        ] {
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        let texts: Vec<_> = store
            .get_messages(&sid)
            .unwrap()
            .into_iter()
            .map(|m| (m.role, m.content))
            .collect();
        assert_eq!(
            texts.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(),
            ["user", "assistant", "tool", "assistant", "assistant"]
        );
        assert_eq!(texts[3].1, "After.");
        assert_eq!(texts[4].1, "Woke up.");
        // The live transcript must match the journal, not append to “After.”.
        assert_eq!(state.last_assistant_text(), Some("Woke up."));
        let (items, settled) = journal::restore_transcript(&store, &sid).unwrap();
        assert_eq!(settled, 0);
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, TranscriptItem::System { .. }))
        );
        assert!(
            store
                .turn_statuses(&sid)
                .unwrap()
                .values()
                .all(|s| *s == hux_core::TurnStatus::Completed)
        );
        // A reply split around a tool call is still one reply for autotitle.
        assert_eq!(store.replied_turns(&sid, 5).unwrap(), 2);
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn user_prompt_overtaking_a_background_run_closes_it() {
        let (path, store, sid, mut state, mut runtime) = journal_fixture();
        handle_runtime_event(
            RuntimeEvent::BackgroundTurnStarted,
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &sid,
        );
        let background = runtime.journal.turn_id().unwrap().to_owned();
        start_user_turn(&store, &sid, &mut state, &mut runtime, "next");
        // Pi's stale background completion is ignored while the prompt streams.
        handle_runtime_event(
            RuntimeEvent::BackgroundTurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &sid,
        );
        assert!(runtime.journal.is_open());
        let statuses = store.turn_statuses(&sid).unwrap();
        assert_eq!(statuses[&background], hux_core::TurnStatus::Completed);
        handle_runtime_event(
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::Cancelled,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &sid,
        );
        let statuses = store.turn_statuses(&sid).unwrap();
        assert!(
            statuses
                .values()
                .all(|s| *s != hux_core::TurnStatus::Running)
        );
        assert!(
            statuses
                .values()
                .any(|s| *s == hux_core::TurnStatus::Cancelled)
        );
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    async fn receive_title(
        store: &SessionStore,
        state: &mut AppState,
        runtime: &mut ActiveRuntime,
    ) {
        let sid = state.session_id.clone();
        let result = runtime.title.rx.take().unwrap().await.unwrap();
        finish_autotitle(Some(result), state, runtime, store, &sid);
    }

    #[tokio::test]
    async fn autotitle_screenshot_queues_one_refinement_with_visible_interpretation() {
        let (store, sid, mut state, mut runtime, driver) = title_fixture();
        let path = "/home/me/screenshots/shot-123.PNG";
        title_turn(&store, &mut state, &mut runtime, path);
        assert_eq!(state.session_name.as_deref(), Some(path));
        assert!(runtime.title.pending_refinement.is_some());
        receive_title(&store, &mut state, &mut runtime).await;
        assert_eq!(state.session_name.as_deref(), Some("Inspect screenshot"));
        receive_title(&store, &mut state, &mut runtime).await;
        let saved = store.get_session(&sid).unwrap().unwrap();
        assert_eq!(saved.title, "Fix clipped sidebar labels");
        assert_eq!(state.session_name.as_deref(), Some(saved.title.as_str()));
        runtime.title.restore(&store, &mut state).unwrap();
        title_turn(&store, &mut state, &mut runtime, "Another request");
        assert!(runtime.title.rx.is_none());
        let prompts = driver.prompts.lock().await;
        assert_eq!(prompts.len(), 2);
        assert!(prompts[0].contains(path));
        assert!(!prompts[0].contains("clipped"));
        assert!(prompts[1].starts_with("Custom title instructions"));
        assert!(prompts[1].contains(path));
        assert!(prompts[1].contains("Assistant: The screenshot shows clipped sidebar labels"));
        assert!(!prompts[1].contains("private thinking"));
    }

    #[tokio::test]
    async fn autotitle_resumes_auto_and_keeps_initial_title_after_failed_refinement() {
        let (store, sid, mut state, mut runtime, driver) = title_fixture();
        title_turn(
            &store,
            &mut state,
            &mut runtime,
            &"Long opening prompt 界".repeat(500),
        );
        receive_title(&store, &mut state, &mut runtime).await;
        assert!(runtime.title.rx.is_none());
        let initial = state.session_name.clone().unwrap();
        runtime.title.restore(&store, &mut state).unwrap();
        handle_runtime_event(
            RuntimeEvent::SessionTitle {
                title: initial.clone(),
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &sid,
        );
        *driver.fail_refinement.lock().await = true;
        title_turn(&store, &mut state, &mut runtime, "Check the sidebar");
        receive_title(&store, &mut state, &mut runtime).await;
        assert_eq!(state.session_name.as_deref(), Some(initial.as_str()));
        assert_eq!(store.get_session(&sid).unwrap().unwrap().title, initial);
        runtime.title.restore(&store, &mut state).unwrap();
        title_turn(&store, &mut state, &mut runtime, "One more");
        assert!(runtime.title.rx.is_none());
        let prompts = driver.prompts.lock().await;
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].chars().count() < 3500);
        assert!(prompts[1].contains("Check the sidebar"));
        assert!(prompts[1].contains("clipped sidebar labels"));
    }

    #[tokio::test]
    async fn autotitle_manual_rename_wins_during_either_pass_and_after_resume() {
        for refining in [false, true] {
            let (store, mut sid, mut state, mut runtime, _) = title_fixture();
            title_turn(&store, &mut state, &mut runtime, "/tmp/shot.png");
            if refining {
                receive_title(&store, &mut state, &mut runtime).await;
            }
            assert!(runtime.title.rx.is_some());
            let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
            handle_slash_command(
                SlashCommand::Name(Some("Pinned".into())),
                "/name Pinned",
                &Config::default(),
                &factory,
                &store,
                Path::new("/tmp"),
                &mut sid,
                &mut state,
                &mut runtime,
            )
            .await
            .unwrap();
            assert!(runtime.title.rx.is_none() && runtime.title.pending_refinement.is_none());
            finish_autotitle(
                Some((sid.clone(), Some("Stale".into()))),
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
            let saved = store.get_session(&sid).unwrap().unwrap();
            assert_eq!(saved.title, "Pinned");
            runtime.title.restore(&store, &mut state).unwrap();
            title_turn(&store, &mut state, &mut runtime, "Continue");
            assert_eq!(runtime.title.source, TitleSource::Manual);
            assert!(runtime.title.rx.is_none());
            assert_eq!(state.session_name.as_deref(), Some("Pinned"));
        }
    }

    #[tokio::test]
    async fn autotitle_disabled_or_unconfigured_never_starts_refinement() {
        for disabled in [true, false] {
            let (store, _, mut state, mut runtime, driver) = title_fixture();
            let mut cfg = Config::default();
            if disabled {
                cfg.autotitle.provider = Some("pi".into());
                cfg.autotitle.enabled = false;
            }
            runtime.title = TitleState::new(cfg, Arc::new(TitleFactory(driver.clone())));
            title_turn(&store, &mut state, &mut runtime, "/tmp/shot.png");
            assert_eq!(state.session_name.is_none(), disabled);
            assert!(runtime.title.rx.is_none());
            assert!(driver.prompts.lock().await.is_empty());
        }
    }

    #[tokio::test]
    async fn autotitle_fallback_greeting_refinement_harness_and_manual_precedence() {
        let (store, sid, mut state, mut runtime, _) = title_fixture();
        runtime.title = TitleState::default();
        // 1. Greeting prompt sets a fallback title that remains refinable.
        maybe_trigger_autotitle("hello", Path::new("/tmp"), &store, &sid, &mut state, &mut runtime);
        assert_eq!(state.session_name.as_deref(), Some("hello"));
        assert_eq!(runtime.title.source, TitleSource::Fallback);
        assert!(runtime.title.refinable);

        // 2. Next substantive prompt refines the greeting fallback once.
        maybe_trigger_autotitle(
            "Add Lua auto-title option for threads",
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        );
        assert_eq!(
            state.session_name.as_deref(),
            Some("Add Lua auto-title option for threads")
        );
        assert!(!runtime.title.refinable);

        // 3. Native harness SessionTitle upgrades fallback/autotitle.
        let evt = RuntimeEvent::SessionTitle {
            title: "Configure Lua auto-title".to_owned(),
        };
        handle_runtime_event(evt, DialogOrigin::Driver, &mut state, &mut runtime, &store, &sid);
        assert_eq!(state.session_name.as_deref(), Some("Configure Lua auto-title"));
        assert_eq!(runtime.title.source, TitleSource::Harness);
        assert_eq!(
            store.get_session(&sid).unwrap().unwrap().title,
            "Configure Lua auto-title"
        );

        // 4. Manual rename locks the title against later harness events.
        apply_session_title(
            "My custom thread name",
            TitleSource::Manual,
            &mut state,
            &mut runtime,
            &store,
            &sid,
        );
        handle_runtime_event(
            RuntimeEvent::SessionTitle {
                title: "Later harness title".to_owned(),
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &sid,
        );
        assert_eq!(state.session_name.as_deref(), Some("My custom thread name"));
        assert_eq!(runtime.title.source, TitleSource::Manual);
    }

    #[tokio::test]
    async fn agent_inbox_delivery_idle_working_blocked_persistence_and_badge_rendering() {
        use tokio::sync::Mutex;

        struct InboxTestDriver {
            supports_steer: bool,
            prompts: Mutex<Vec<String>>,
            steers: Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl DriverSession for InboxTestDriver {
            fn provider_name(&self) -> &'static str {
                "pi"
            }
            fn native_session_id(&self) -> Option<String> {
                None
            }
            fn current_model(&self) -> Option<String> {
                Some("claude-opus-5-5".to_owned())
            }
            fn capabilities(&self) -> hux_core::DriverCapabilities {
                hux_core::DriverCapabilities::default()
            }
            async fn send_prompt(&self, prompt: &str) -> Result<()> {
                self.prompts.lock().await.push(prompt.to_owned());
                Ok(())
            }
            async fn steer(&self, prompt: &str) -> Result<()> {
                if self.supports_steer {
                    self.steers.lock().await.push(prompt.to_owned());
                    Ok(())
                } else {
                    Err(hux_core::CoreError::Unsupported {
                        provider: "pi".to_owned(),
                        operation: "steer".to_owned(),
                    })
                }
            }
            async fn interrupt(&self) -> Result<()> {
                Ok(())
            }
            async fn set_model(&self, _model: &str) -> Result<()> {
                Ok(())
            }
            async fn respond_approval(
                &self,
                _request_id: &str,
                _decision: ApprovalDecision,
            ) -> Result<()> {
                Ok(())
            }
            async fn close(&self) -> Result<()> {
                Ok(())
            }
        }

        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("Worker", "pi", Some("claude-opus-5-5"), "/srv/repo-b", None)
            .unwrap();
        let sid = rec.id.clone();

        let (_tx, rx) = mpsc::unbounded_channel();
        let steer_driver = Arc::new(InboxTestDriver {
            supports_steer: true,
            prompts: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
        });
        let mut state = AppState::with_cwd(
            PathBuf::from("/srv/repo-b"),
            "pi".to_owned(),
            Some("claude-opus-5-5".to_owned()),
            ApprovalMode::Ask,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            driver: steer_driver.clone(),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: vec![],
            driver_kind: Some(DriverKind::PiRpc),
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
        };

        let sender = AgentMessageSender {
            host: Some("artix".to_owned()),
            pane_id: Some("parent123456".to_owned()),
            session: Some("sess-coord".to_owned()),
            cwd: Some("/srv/repo-a".to_owned()),
            title: Some("Coordinator".to_owned()),
        };

        // 1. Idle -> starts a new turn immediately with <message_from_pane ...> envelope.
        let r1 = handle_incoming_agent_message(
            AgentDeliverRequest {
                from: sender.clone(),
                body: "Please run cargo test in repo-b".to_owned(),
                mode: DeliveryMode::Auto,
            },
            "worker-pane",
            Path::new("/srv/repo-b"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(r1.delivery, DeliveryOutcome::Started);
        assert_eq!(r1.pane_id, "worker-pane");
        assert_eq!(r1.session_id, sid);
        assert!(state.streaming);
        {
            let prompts = steer_driver.prompts.lock().await;
            assert_eq!(prompts.len(), 1);
            assert!(prompts[0].contains("<message_from_pane host=\"artix\" pane_id=\"parent123456\" cwd=\"/srv/repo-a\" title=\"Coordinator\""));
            assert!(prompts[0].contains("Please run cargo test in repo-b"));
            assert!(prompts[0].ends_with("</message_from_pane>"));
        }

        // 2. Working + steering-capable driver + mode=Auto -> Steered mid-turn & persisted.
        let r2 = handle_incoming_agent_message(
            AgentDeliverRequest {
                from: sender.clone(),
                body: "Also run clippy".to_owned(),
                mode: DeliveryMode::Auto,
            },
            "worker-pane",
            Path::new("/srv/repo-b"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(r2.delivery, DeliveryOutcome::Steered);
        assert_eq!(steer_driver.steers.lock().await.len(), 1);

        // 3. Working + mode=Queue -> enqueued cleanly (does not steer).
        let r3 = handle_incoming_agent_message(
            AgentDeliverRequest {
                from: sender.clone(),
                body: "Report summary next".to_owned(),
                mode: DeliveryMode::Queue,
            },
            "worker-pane",
            Path::new("/srv/repo-b"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(r3.delivery, DeliveryOutcome::Queued);
        assert_eq!(state.queued_agent_messages.len(), 1);

        // 4. Blocked (approval modal open) -> enqueued cleanly without disturbing modal!
        state.pending_approval = Some(hux_core::ApprovalRequest {
            request_id: "apr-1".to_owned(),
            title: "Run bash".to_owned(),
            tool_name: Some("bash".to_owned()),
            detail: None,
            raw_input: None,
            options: vec![],
        });
        let r4 = handle_incoming_agent_message(
            AgentDeliverRequest {
                from: sender.clone(),
                body: "Queued behind approval".to_owned(),
                mode: DeliveryMode::Steer,
            },
            "worker-pane",
            Path::new("/srv/repo-b"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(r4.delivery, DeliveryOutcome::Queued);
        assert!(state.pending_approval.is_some());
        assert_eq!(state.queued_agent_messages.len(), 2);

        // 5. Blocked (rate limit wait while idle) -> enqueued cleanly!
        state.pending_approval = None;
        state.streaming = false;
        state.rate_limit_blocked = true;
        let r5 = handle_incoming_agent_message(
            AgentDeliverRequest {
                from: sender.clone(),
                body: "Queued behind rate limit".to_owned(),
                mode: DeliveryMode::Auto,
            },
            "worker-pane",
            Path::new("/srv/repo-b"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(r5.delivery, DeliveryOutcome::Queued);
        assert!(!state.streaming);
        assert_eq!(state.queued_agent_messages.len(), 3);

        // 6. Unblock & drain -> starts the first queued agent message cleanly.
        let drain_cfg = Config::default();
        let drain_factory: Arc<dyn DriverFactory> =
            Arc::new(hux_drivers::DefaultDriverFactory::default());
        state.rate_limit_blocked = false;
        drain_queued_turns(
            &drain_cfg,
            &drain_factory,
            Path::new("/srv/repo-b"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(state.streaming);
        assert_eq!(state.queued_agent_messages.len(), 2);
        assert_eq!(steer_driver.prompts.lock().await.len(), 2);

        // 7. Working + non-steering driver + mode=Auto -> falls back to Queued.
        let no_steer_driver = Arc::new(InboxTestDriver {
            supports_steer: false,
            prompts: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
        });
        runtime.driver = no_steer_driver;
        let r6 = handle_incoming_agent_message(
            AgentDeliverRequest {
                from: sender.clone(),
                body: "Fallback queue when no steer".to_owned(),
                mode: DeliveryMode::Auto,
            },
            "worker-pane",
            Path::new("/srv/repo-b"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(r6.delivery, DeliveryOutcome::Queued);

        // 8. Verify TUI renders distinct sender badge & SQLite persistence survives /handoff and reload!
        let rendered = render_state_to_ansi(&mut state, 100, 30);
        assert!(rendered.contains("Agent message"), "missing Agent message badge in TUI");
        assert!(rendered.contains("Coordinator"), "missing sender title in TUI badge");
        assert!(rendered.contains("Agent queued"), "missing queued agent indicator in TUI");

        let handoff = store.build_handoff_context(&sid, 16_000).unwrap();
        assert!(handoff.contains("AGENT_MESSAGE"));
        assert!(handoff.contains("Please run cargo test in repo-b"));
        assert!(handoff.contains("Also run clippy"));
        assert!(handoff.contains("Report summary next"));

        let stored = store.get_messages(&sid).unwrap();
        assert!(stored.len() >= 3);
        let reloaded = transcript_item_from_stored(stored[0].clone());
        match reloaded {
            TranscriptItem::AgentMessage { from, text } => {
                assert_eq!(from.host.as_deref(), Some("artix"));
                assert_eq!(from.pane_id.as_deref(), Some("parent123456"));
                assert_eq!(text, "Please run cargo test in repo-b");
            }
            other => panic!("expected AgentMessage on reload, got {other:?}"),
        }
    }

    #[test]
    fn subagent_slash_parsing_tool_capture_and_tui_rendering() {
        assert_eq!(
            parse_slash_command("/fork -p pi --shared Audit the sidebar"),
            Some(SlashCommand::Fork(Some("-p pi --shared Audit the sidebar".to_owned())))
        );
        assert_eq!(parse_slash_command("/subagents"), Some(SlashCommand::Subagents));

        let (flags, prompt) =
            parse_fork_slash_args("-p pi -m claude-sonnet --shared Investigate layout").unwrap();
        assert_eq!(flags, vec!["-p", "pi", "-m", "claude-sonnet", "--shared"]);
        assert_eq!(prompt, "Investigate layout");

        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp/repo"),
            "agy".to_owned(),
            Some("gemini-4-neon".to_owned()),
            ApprovalMode::Yolo,
            "sess-1".to_owned(),
        );
        state.parent_pane_id = Some("coord998877".to_owned());

        let tool_out = serde_json::json!({
            "pane_id": "child112233",
            "title": "Research T3 subagents",
            "provider": "pi",
            "model": "claude-sonnet",
            "worktree": "isolated",
            "branch": "keel/research-t3"
        })
        .to_string();
        maybe_record_subagent_from_tool(
            &mut state,
            "keel_fork_agent",
            Some("keel_fork_agent"),
            ToolCallStatus::Completed,
            Some(&tool_out),
        );
        assert_eq!(state.subagents.len(), 1);
        assert_eq!(state.subagents[0].pane_id, "child112233");

        state.items.push(TranscriptItem::Subagent(state.subagents[0].clone()));
        let rendered = render_state_to_ansi(&mut state, 110, 30);
        assert!(rendered.contains("subagent"), "missing subagent card in TUI");
        assert!(rendered.contains("Research T3 subagents"), "missing subagent title in TUI");
        assert!(rendered.contains("pi/claude-sonnet"), "missing provider/model in TUI");
        assert!(rendered.contains("subagents (1)"), "missing live subagents strip in TUI");
        assert!(rendered.contains("subagent of 998877"), "missing parent lineage badge in footer");
    }

    #[tokio::test]
    async fn model_switch_cycle_and_prompt_recover_after_provider_exit() {
        use std::sync::Mutex;

        struct ExitedDriver {
            model: Option<String>,
            native_id: Option<String>,
        }

        #[async_trait::async_trait]
        impl DriverSession for ExitedDriver {
            fn provider_name(&self) -> &str {
                "pi"
            }
            fn native_session_id(&self) -> Option<String> {
                self.native_id.clone()
            }
            fn current_model(&self) -> Option<String> {
                self.model.clone()
            }
            fn capabilities(&self) -> DriverCapabilities {
                DriverCapabilities::default()
            }
            async fn send_prompt(&self, _prompt: &str) -> Result<()> {
                Err(CoreError::ProcessExited {
                    provider: "pi".to_owned(),
                    detail: "stdout closed".to_owned(),
                })
            }
            async fn set_model(&self, _model: &str) -> Result<()> {
                Err(CoreError::ProcessExited {
                    provider: "pi".to_owned(),
                    detail: "stdout closed".to_owned(),
                })
            }
            async fn interrupt(&self) -> Result<()> {
                Ok(())
            }
            async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<()> {
                Ok(())
            }
            async fn close(&self) -> Result<()> {
                Ok(())
            }
        }

        struct LiveDriver {
            model: Option<String>,
            prompts: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl DriverSession for LiveDriver {
            fn provider_name(&self) -> &str {
                "pi"
            }
            fn native_session_id(&self) -> Option<String> {
                None
            }
            fn current_model(&self) -> Option<String> {
                self.model.clone()
            }
            fn capabilities(&self) -> DriverCapabilities {
                DriverCapabilities {
                    supports_model_switch: true,
                    ..DriverCapabilities::default()
                }
            }
            async fn send_prompt(&self, prompt: &str) -> Result<()> {
                self.prompts.lock().unwrap().push(prompt.to_owned());
                Ok(())
            }
            async fn set_model(&self, _model: &str) -> Result<()> {
                Ok(())
            }
            async fn interrupt(&self) -> Result<()> {
                Ok(())
            }
            async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<()> {
                Ok(())
            }
            async fn close(&self) -> Result<()> {
                Ok(())
            }
        }

        struct RecoveryFactory {
            starts: Arc<Mutex<Vec<(Option<String>, Option<String>)>>>,
            prompts: Arc<Mutex<Vec<String>>>,
            fail_model: Option<String>,
        }

        #[async_trait::async_trait]
        impl DriverFactory for RecoveryFactory {
            async fn start(
                &self,
                _provider_name: &str,
                _provider_cfg: &hux_core::ProviderConfig,
                opts: SessionStartOptions,
            ) -> Result<(
                Arc<dyn DriverSession>,
                mpsc::UnboundedReceiver<RuntimeEvent>,
            )> {
                self.starts
                    .lock()
                    .unwrap()
                    .push((opts.model.clone(), opts.resume_native_id.clone()));
                if self.fail_model.as_deref() == opts.model.as_deref()
                    && opts.model.is_some()
                {
                    return Err(CoreError::ProcessExited {
                        provider: "pi".to_owned(),
                        detail: "Error: Model not found".to_owned(),
                    });
                }
                let (_tx, rx) = mpsc::unbounded_channel();
                tokio::spawn(async move {
                    let _keep = _tx;
                    std::future::pending::<()>().await;
                });
                Ok((
                    Arc::new(LiveDriver {
                        model: opts.model,
                        prompts: Arc::clone(&self.prompts),
                    }),
                    rx,
                ))
            }
        }

        let config = Config::default();
        let starts = Arc::new(Mutex::new(Vec::new()));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let factory: Arc<dyn DriverFactory> = Arc::new(RecoveryFactory {
            starts: Arc::clone(&starts),
            prompts: Arc::clone(&prompts),
            fail_model: Some("ai-router:claude-opus-5-5".to_owned()),
        });

        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("Test", "pi", Some("ai-router:claude-opus-5-5"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        store
            .append_message(
                &sid,
                "user",
                "Initial research task",
                "pi",
                Some("ai-router:claude-opus-5-5"),
            )
            .unwrap();

        let (dead_tx, dead_rx) = mpsc::unbounded_channel();
        drop(dead_tx);
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router:claude-opus-5-5".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        state.provider_exited = true;
        state.provider_models.insert(
            "pi".to_owned(),
            vec![
                ModelInfo {
                    id: "ai-router/claude-opus-5-5".to_owned(),
                    name: "Claude Opus".to_owned(),
                    provider: Some("ai-router".to_owned()),
                    context_window: None,
                    supports_reasoning: None,
                },
                ModelInfo {
                    id: "ai-router/gpt-6.2-sol".to_owned(),
                    name: "GPT 6.2".to_owned(),
                    provider: Some("ai-router".to_owned()),
                    context_window: None,
                    supports_reasoning: None,
                },
            ],
        );

        let mut runtime = ActiveRuntime {
            driver: Arc::new(ExitedDriver {
                model: Some("ai-router:claude-opus-5-5".to_owned()),
                native_id: None,
            }),
            events_rx: dead_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            inbox: None,
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
            catalog: CatalogDiscovery::default(),
            title: TitleState::default(),
            journal: journal::TurnJournal::default(),
        };

        // 1. Prompting `go` while configured with the broken model attempts reconnect,
        // surfaces the real error, and does NOT pollute transcript with a broken turn.
        submit_prompt_text(
            "go",
            "go",
            &config,
            &factory,
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(state.provider_exited);
        assert!(state
            .items
            .iter()
            .all(|it| !matches!(it, TranscriptItem::User { text } if text == "go")));
        assert!(state.items.iter().any(|it| matches!(
            it,
            TranscriptItem::System { text, level: NoticeLevel::Error }
                if text.contains("Failed to reconnect to pi") && text.contains("Error: Model not found")
        )));

        // 2. Switching model on the SAME provider via `/model` respawns with handoff instead of
        // calling `set_model` on the dead process.
        handle_slash_command(
            SlashCommand::Model(Some("ai-router/gpt-6.2-sol".to_owned())),
            "/model ai-router/gpt-6.2-sol",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!state.provider_exited);
        assert_eq!(state.model.as_deref(), Some("ai-router/gpt-6.2-sol"));
        assert!(
            runtime
                .pending_handoff
                .as_deref()
                .is_some_and(|h| h.contains("Initial research task")),
            "expected handoff context carrying initial prompt"
        );

        // 3. Even if `provider_exited` wasn't flipped yet (race), `set_model_in_place` recovers on ProcessExited.
        runtime.driver = Arc::new(ExitedDriver {
            model: Some("ai-router/gpt-6.2-sol".to_owned()),
            native_id: None,
        });
        handle_slash_command(
            SlashCommand::Model(Some("ai-router/claude-opus-5-5".to_owned())),
            "/model ai-router/claude-opus-5-5",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!state.provider_exited);
        assert_eq!(state.model.as_deref(), Some("ai-router/claude-opus-5-5"));

        // 4. Ctrl+P (`cycle_model`) while exited uses cached provider models and respawns cleanly.
        state.provider_exited = true;
        state.cached_models.clear();
        state.models_loaded = false;
        cycle_model(
            false,
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(!state.provider_exited);
        assert_eq!(state.model.as_deref(), Some("ai-router/gpt-6.2-sol"));

        // 5. After a mid-session exit on a valid model, submitting `"go"` auto-reconnects
        // (trying native resume first) and dispatches the prompt!
        let (second_tx, second_rx) = mpsc::unbounded_channel();
        drop(second_tx);
        runtime.driver = Arc::new(ExitedDriver {
            model: Some("ai-router/gpt-6.2-sol".to_owned()),
            native_id: Some("pi-native-42".to_owned()),
        });
        runtime.events_rx = second_rx;
        runtime.pending_handoff = None;
        state.provider_exited = true;

        submit_prompt_text(
            "go",
            "go",
            &config,
            &factory,
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(!state.provider_exited);
        assert!(state.streaming);
        assert_eq!(
            starts.lock().unwrap().last(),
            Some(&(
                Some("ai-router/gpt-6.2-sol".to_owned()),
                Some("pi-native-42".to_owned())
            ))
        );
        assert!(
            prompts.lock().unwrap().iter().any(|p| p.contains("go")),
            "expected prompt 'go' dispatched after auto-reconnect"
        );
    }
}

#[cfg(test)]
mod chat_action_tests {
    use super::*;
    use hux_core::chat::{
        ChatAction, ChatActionOutcome, ChatActionParams, ChatApprovalDecision, ChatDelivery,
        ChatDialogResponse, ChatErrorReason, ChatItemBody, ChatPhase, ChatSnapshotParams,
    };
    use hux_core::{ApprovalOption, ApprovalRequest, ToolCallStatus, UiDialogRequest};
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct Recorded {
        prompts: Vec<String>,
        steers: Vec<String>,
        follow_ups: Vec<String>,
        interrupts: usize,
        approvals: Vec<(String, String)>,
        dialogs: Vec<(String, String)>,
        models: Vec<String>,
        thinking: Vec<ThinkingLevel>,
        compacts: Vec<Option<String>>,
        /// (mime, base64) per image of each image prompt.
        image_prompts: Vec<(String, Vec<(String, String)>)>,
        images_supported: bool,
        reject_images: bool,
    }

    struct RecordingDriver(Arc<StdMutex<Recorded>>);

    #[async_trait::async_trait]
    impl DriverSession for RecordingDriver {
        fn provider_name(&self) -> &'static str {
            "fake"
        }
        fn native_session_id(&self) -> Option<String> {
            None
        }
        fn current_model(&self) -> Option<String> {
            Some(
                self.0
                    .lock()
                    .unwrap()
                    .models
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "fake-1".to_owned()),
            )
        }
        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }
        async fn send_prompt(&self, prompt: &str) -> Result<()> {
            self.0.lock().unwrap().prompts.push(prompt.to_owned());
            Ok(())
        }
        async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
            self.0.lock().unwrap().thinking.push(level);
            Ok(())
        }
        async fn compact(&self, instructions: Option<&str>) -> Result<Option<String>> {
            self.0
                .lock()
                .unwrap()
                .compacts
                .push(instructions.map(str::to_owned));
            Ok(Some("Compacted 12 messages.".to_owned()))
        }
        fn supports_image_prompts(&self) -> bool {
            self.0.lock().unwrap().images_supported
        }
        async fn dispatch_registered_with_images(
            &self,
            prompt: &str,
            images: &[hux_core::driver::PromptImage<'_>],
            _registration: Option<tokio::sync::watch::Receiver<u64>>,
        ) -> Result<hux_core::driver::PromptDispatch> {
            if self.0.lock().unwrap().reject_images {
                return Err(CoreError::Unsupported {
                    provider: "fake".into(),
                    operation: "image prompts".into(),
                });
            }
            let images = images
                .iter()
                .map(|i| (i.mime_type.to_owned(), i.data.to_owned()))
                .collect();
            self.0
                .lock()
                .unwrap()
                .image_prompts
                .push((prompt.to_owned(), images));
            Ok(hux_core::driver::PromptDispatch::Sent)
        }
        async fn steer(&self, prompt: &str) -> Result<()> {
            self.0.lock().unwrap().steers.push(prompt.to_owned());
            Ok(())
        }
        async fn follow_up(&self, prompt: &str) -> Result<()> {
            self.0.lock().unwrap().follow_ups.push(prompt.to_owned());
            Ok(())
        }
        async fn interrupt(&self) -> Result<()> {
            self.0.lock().unwrap().interrupts += 1;
            Ok(())
        }
        async fn set_model(&self, model: &str) -> Result<()> {
            self.0.lock().unwrap().models.push(model.to_owned());
            Ok(())
        }
        async fn respond_approval(&self, id: &str, decision: ApprovalDecision) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .approvals
                .push((id.to_owned(), serde_json::to_string(&decision).unwrap()));
            Ok(())
        }
        async fn respond_ui_dialog(&self, id: &str, resp: UiDialogResponse) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .dialogs
                .push((id.to_owned(), serde_json::to_string(&resp).unwrap()));
            Ok(())
        }
        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    struct NoFactory;

    #[async_trait::async_trait]
    impl DriverFactory for NoFactory {
        async fn start(
            &self,
            _provider_name: &str,
            _provider_cfg: &hux_core::ProviderConfig,
            _opts: SessionStartOptions,
        ) -> Result<(Arc<dyn DriverSession>, mpsc::UnboundedReceiver<RuntimeEvent>)> {
            Err(CoreError::Config("no restarts in this test".into()))
        }
    }

    struct Fixture {
        config: Config,
        factory: Arc<dyn DriverFactory>,
        store: SessionStore,
        sid: String,
        state: AppState,
        runtime: ActiveRuntime,
        chat: chat::ChatPublisher,
        rec: Arc<StdMutex<Recorded>>,
        n: usize,
        cwd: PathBuf,
        _events_tx: mpsc::UnboundedSender<RuntimeEvent>,
    }

    impl Fixture {
        fn new() -> Self {
            let store = SessionStore::open_in_memory().unwrap();
            let sid = store
                .create_session("Chat", "fake", Some("fake-1"), "/tmp", None)
                .unwrap()
                .id;
            let rec = Arc::new(StdMutex::new(Recorded::default()));
            let (events_tx, rx) = mpsc::unbounded_channel();
            let runtime = ActiveRuntime {
                driver: Arc::new(RecordingDriver(rec.clone())),
                events_rx: rx,
                models_rx: None,
                thinking_levels_rx: None,
                bash_rx: None,
                bash_abort_tx: None,
                prompt_rx: None,
                pending_handoff: None,
                assistant_buf: String::new(),
                herdr: HerdrReporter::noop(),
                inbox: None,
                turn_blocked_by_error: false,
                pi_compat: PiCompatRegistry::default(),
                bridge: None,
                bridge_rx: None,
                provider_commands: vec![],
                driver_kind: None,
                catalog: CatalogDiscovery::default(),
                title: TitleState::default(),
                journal: journal::TurnJournal::default(),
            };
            let state = AppState::with_cwd(
                PathBuf::from("/tmp"),
                "fake".to_owned(),
                Some("fake-1".to_owned()),
                ApprovalMode::Ask,
                sid.clone(),
            );
            let mut chat = chat::ChatPublisher::new();
            chat.sync(&state);
            let mut config = Config::default();
            config.providers.insert(
                "fake".to_owned(),
                hux_core::ProviderConfig {
                    driver: DriverKind::Acp,
                    command: vec!["fake-agent".to_owned()],
                    env: std::collections::BTreeMap::new(),
                    model: None,
                    description: None,
                    enabled: Some(true),
                },
            );
            Self {
                config,
                factory: Arc::new(NoFactory),
                store,
                sid,
                state,
                runtime,
                chat,
                rec,
                n: 0,
                cwd: PathBuf::from("/tmp"),
                _events_tx: events_tx,
            }
        }

        fn params(&mut self, action: ChatAction) -> ChatActionParams {
            self.n += 1;
            ChatActionParams {
                protocol: 1,
                pane_id: Some("pane".into()),
                session_id: self.sid.clone(),
                epoch: self.chat.epoch().to_owned(),
                action_id: format!("act-{}", self.n),
                action,
                client: None,
            }
        }

        async fn apply(
            &mut self,
            params: ChatActionParams,
        ) -> std::result::Result<hux_core::chat::ChatActionResult, hux_core::chat::ChatError>
        {
            let mut sid = self.sid.clone();
            let res = handle_chat_action(
                params,
                &mut self.chat,
                &self.config,
                &self.factory,
                &mut self.cwd,
                &self.store,
                &mut sid,
                &mut self.state,
                &mut self.runtime,
            )
            .await;
            self.sid = sid;
            res
        }

        fn snapshot(&mut self) -> hux_core::chat::ChatSnapshot {
            self.chat.sync(&self.state);
            self.chat
                .snapshot(&self.state, "pane", &ChatSnapshotParams::default())
                .unwrap()
        }
    }

    /// Starts recorded drivers and remembers each start's cwd and model; fails on demand.
    type Starts = Arc<StdMutex<Vec<(PathBuf, Option<String>)>>>;

    struct CwdFactory {
        starts: Starts,
        fail: Arc<std::sync::atomic::AtomicBool>,
        rec: Arc<StdMutex<Recorded>>,
    }

    #[async_trait::async_trait]
    impl DriverFactory for CwdFactory {
        async fn start(
            &self,
            _provider_name: &str,
            _provider_cfg: &hux_core::ProviderConfig,
            opts: SessionStartOptions,
        ) -> Result<(Arc<dyn DriverSession>, mpsc::UnboundedReceiver<RuntimeEvent>)> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CoreError::Config("provider refused to start".into()));
            }
            self.starts.lock().unwrap().push((opts.cwd.clone(), opts.model.clone()));
            let (_tx, rx) = mpsc::unbounded_channel();
            Ok((Arc::new(RecordingDriver(self.rec.clone())), rx))
        }
    }

    #[tokio::test]
    async fn directories_list_any_time_and_move_only_when_idle_keeping_context() {
        let tmp = std::env::temp_dir().join(format!(
            "hux-cwd-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let root = std::fs::canonicalize(&tmp).unwrap();
        std::fs::create_dir_all(root.join("proj/src")).unwrap();
        std::fs::create_dir(root.join("other")).unwrap();
        let root_s = root.to_str().unwrap().to_owned();

        let mut fx = Fixture::new();
        let starts = Arc::new(StdMutex::new(Vec::new()));
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        fx.factory = Arc::new(CwdFactory {
            starts: starts.clone(),
            fail: fail.clone(),
            rec: fx.rec.clone(),
        });
        assert!(fx.snapshot().capabilities.directories);

        // A conversation with history, mid-turn.
        let p = fx.params(submit("remember ORBIT-42", None));
        fx.apply(p).await.unwrap();
        fx.store
            .append_message(&fx.sid, "user", "remember ORBIT-42", "fake", Some("fake-1"))
            .unwrap();
        assert!(fx.state.streaming);

        // Listing is read-only and served while streaming.
        let p = fx.params(ChatAction::ListDirectories { path: root_s.clone() });
        let listed = fx.apply(p.clone()).await.unwrap();
        assert_eq!(listed.outcome, ChatActionOutcome::Listed);
        let dirs = listed.directories.unwrap();
        assert_eq!(dirs.path, root_s);
        assert_eq!(dirs.entries, ["other", "proj"]);
        assert_eq!(dirs.parent.as_deref(), root.parent().and_then(|p| p.to_str()));
        // Not a ledger entry: a retry lists again rather than replaying.
        assert!(!fx.apply(p).await.unwrap().duplicate);
        let mut stale = fx.params(ChatAction::ListDirectories { path: root_s.clone() });
        stale.session_id = "other".into();
        assert_eq!(fx.apply(stale).await.unwrap_err().reason, ChatErrorReason::StaleSession);
        let p = fx.params(ChatAction::ListDirectories { path: format!("{root_s}/missing") });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::InvalidParams);

        // Moving mid-turn is refused without side effects.
        let target = format!("{root_s}/proj");
        let p = fx.params(ChatAction::SetDirectory { path: target.clone() });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::Busy);
        assert!(starts.lock().unwrap().is_empty());
        fx.state.streaming = false;

        // A failed start keeps the old driver and directory.
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let p = fx.params(ChatAction::SetDirectory { path: target.clone() });
        let err = fx.apply(p).await.unwrap_err();
        assert_eq!(err.reason, ChatErrorReason::CommandFailed);
        assert!(err.detail.contains("still working in /tmp"), "{}", err.detail);
        assert_eq!(fx.cwd, PathBuf::from("/tmp"));
        assert_eq!(fx.snapshot().session.cwd, "/tmp");
        fail.store(false, std::sync::atomic::Ordering::SeqCst);

        // Stale epoch is refused.
        let mut p = fx.params(ChatAction::SetDirectory { path: target.clone() });
        p.epoch = "old".into();
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::StaleEpoch);

        let epoch = fx.chat.epoch().to_owned();
        let before = fx.snapshot();
        let p = fx.params(ChatAction::SetDirectory { path: target.clone() });
        let moved = fx.apply(p.clone()).await.unwrap();
        assert_eq!(moved.outcome, ChatActionOutcome::Applied);
        assert_eq!(moved.notice.as_deref(), Some(format!("Working directory: {target}").as_str()));
        assert_eq!((moved.next_session_id.as_ref(), moved.next_epoch.as_ref()), (None, None));
        assert!(moved.revision > before.revision);
        // Same session and epoch; the provider restarted in the new directory with the model.
        assert_eq!(fx.chat.epoch(), epoch);
        assert_eq!(*starts.lock().unwrap(), vec![(PathBuf::from(&target), Some("fake-1".to_owned()))]);
        assert_eq!(fx.cwd, PathBuf::from(&target));
        let snap = fx.snapshot();
        assert_eq!(snap.session.cwd, target);
        assert_eq!(snap.epoch, epoch);
        assert!(snap.history.total >= before.history.total);
        // Context travels with the next prompt and the move is persisted.
        assert!(fx.runtime.pending_handoff.as_deref().unwrap().contains("ORBIT-42"));
        assert_eq!(fx.store.get_session(&fx.sid).unwrap().unwrap().cwd, target);
        assert_eq!(
            fx.store
                .latest_session(Some(&target))
                .unwrap()
                .map(|r| r.id),
            Some(fx.sid.clone())
        );
        // Retried action id: stored result, no second restart.
        assert!(fx.apply(p).await.unwrap().duplicate);
        assert_eq!(starts.lock().unwrap().len(), 1);
        let p = fx.params(submit("next", None));
        fx.apply(p).await.unwrap();
        assert!(fx.rec.lock().unwrap().prompts.last().unwrap().contains("ORBIT-42"));
        fx.state.streaming = false;
        // (Autotitling may start a helper process; count from here.)
        let started = starts.lock().unwrap().len();

        // Same directory (also via a symlink): applied, no restart.
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("proj"), root.join("link")).unwrap();
        let p = fx.params(ChatAction::SetDirectory { path: format!("{root_s}/link") });
        let same = fx.apply(p).await.unwrap();
        assert!(same.notice.unwrap().starts_with("Working directory unchanged"));
        assert_eq!(starts.lock().unwrap().len(), started);
        // Non-directories and unnormalized paths are refused.
        std::fs::write(root.join("file"), "x").unwrap();
        let p = fx.params(ChatAction::SetDirectory { path: format!("{root_s}/file") });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::InvalidParams);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn submit(text: &str, delivery: Option<ChatDelivery>) -> ChatAction {
        ChatAction::Submit {
            text: text.to_owned(),
            delivery,
        }
    }

    #[tokio::test]
    async fn submit_steer_follow_up_and_duplicates() {
        let mut fx = Fixture::new();
        let first = fx.params(submit("hello there", None));
        let r = fx.apply(first.clone()).await.unwrap();
        assert_eq!(r.outcome, ChatActionOutcome::Started);
        assert_eq!(r.turn, 1);
        assert!(fx.state.streaming);
        assert_eq!(fx.rec.lock().unwrap().prompts, vec!["hello there".to_owned()]);
        assert!(matches!(
            fx.state.items.last(),
            Some(TranscriptItem::User { text }) if text == "hello there"
        ));

        // Reconnect retry with the same action_id: original result, not re-sent.
        let dup = fx.apply(first).await.unwrap();
        assert!(dup.duplicate);
        assert_eq!(dup.revision, r.revision);
        assert_eq!(fx.rec.lock().unwrap().prompts.len(), 1);

        let p = fx.params(submit("steer this", Some(ChatDelivery::Auto)));
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Steered);
        let p = fx.params(submit("later", Some(ChatDelivery::FollowUp)));
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        let rec = fx.rec.lock().unwrap();
        assert_eq!(rec.steers, vec!["steer this".to_owned()]);
        assert_eq!(rec.follow_ups, vec!["later".to_owned()]);
        drop(rec);
        let snap = fx.snapshot();
        assert_eq!(snap.queue.steering, vec!["steer this".to_owned()]);
        assert_eq!(snap.status.phase, ChatPhase::Working);
    }

    #[tokio::test]
    async fn stale_session_epoch_and_turn_are_rejected_without_side_effects() {
        let mut fx = Fixture::new();
        let mut p = fx.params(submit("x", None));
        p.session_id = "other".into();
        assert_eq!(
            fx.apply(p).await.unwrap_err().reason,
            ChatErrorReason::StaleSession
        );
        let mut p = fx.params(submit("x", None));
        p.epoch = "old-epoch".into();
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::StaleEpoch);
        assert_eq!(fx.rec.lock().unwrap().prompts.len(), 0);

        // Cancel while idle, then for a stale turn.
        let p = fx.params(ChatAction::Cancel { turn: 0 });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::NotStreaming);
        let p = fx.params(submit("go", None));
        fx.apply(p).await.unwrap();
        let p = fx.params(ChatAction::Cancel { turn: 0 });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::StaleRequest);
        assert_eq!(fx.rec.lock().unwrap().interrupts, 0);
        let turn = fx.chat.turn();
        let p = fx.params(ChatAction::Cancel { turn });
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Cancelled);
        assert_eq!(fx.rec.lock().unwrap().interrupts, 1);

        // A cleared transcript (/new) moves the epoch; old-epoch actions are refused.
        let old_epoch = fx.chat.epoch().to_owned();
        fx.state.items.clear();
        fx.chat.sync(&fx.state);
        assert_ne!(fx.chat.epoch(), old_epoch);
        let mut p = fx.params(submit("x", None));
        p.epoch = old_epoch;
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::StaleEpoch);
    }

    fn approval_request() -> ApprovalRequest {
        ApprovalRequest {
            request_id: "appr-1".into(),
            title: "Run rm -rf build".into(),
            tool_name: Some("bash".into()),
            detail: None,
            raw_input: None,
            options: vec![
                ApprovalOption {
                    id: "once".into(),
                    label: "Allow".into(),
                    kind: ApprovalOptionKind::AllowOnce,
                },
                ApprovalOption {
                    id: "always".into(),
                    label: "Always".into(),
                    kind: ApprovalOptionKind::AllowAlways,
                },
                ApprovalOption {
                    id: "no".into(),
                    label: "Reject".into(),
                    kind: ApprovalOptionKind::RejectOnce,
                },
            ],
        }
    }

    #[tokio::test]
    async fn approvals_are_validated_and_resolved_like_the_tui() {
        let mut fx = Fixture::new();
        fx.state.streaming = true;
        fx.state.pending_approval = Some(approval_request());
        let snap = fx.snapshot();
        assert_eq!(snap.status.phase, ChatPhase::Blocked);
        assert_eq!(snap.pending.approval.as_ref().unwrap().options.len(), 3);

        let p = fx.params(ChatAction::Approval {
            request_id: "appr-0".into(),
            option_id: None,
            decision: Some(ChatApprovalDecision::AllowOnce),
            reason: None,
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::StaleRequest);
        let p = fx.params(ChatAction::Approval {
            request_id: "appr-1".into(),
            option_id: Some("bogus".into()),
            decision: None,
            reason: None,
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::InvalidParams);
        let p = fx.params(ChatAction::Approval {
            request_id: "appr-1".into(),
            option_id: Some("no".into()),
            decision: Some(ChatApprovalDecision::AllowOnce),
            reason: None,
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::InvalidParams);
        assert!(fx.state.pending_approval.is_some());
        assert_eq!(fx.rec.lock().unwrap().approvals.len(), 0);

        let p = fx.params(ChatAction::Approval {
            request_id: "appr-1".into(),
            option_id: None,
            decision: Some(ChatApprovalDecision::AllowSession),
            reason: None,
        });
        assert_eq!(fx.apply(p.clone()).await.unwrap().outcome, ChatActionOutcome::Resolved);
        assert!(fx.state.pending_approval.is_none());
        {
            let rec = fx.rec.lock().unwrap();
            assert_eq!(rec.approvals.len(), 1);
            assert!(rec.approvals[0].1.contains("allow_session"));
            assert!(rec.approvals[0].1.contains("always"));
        }
        // Answered once: a second, different action for the same request is stale.
        let p2 = fx.params(ChatAction::Approval {
            request_id: "appr-1".into(),
            option_id: Some("once".into()),
            decision: None,
            reason: None,
        });
        assert_eq!(fx.apply(p2).await.unwrap_err().reason, ChatErrorReason::StaleRequest);
        assert!(fx.apply(p).await.unwrap().duplicate);
        assert_eq!(fx.rec.lock().unwrap().approvals.len(), 1);
    }

    #[tokio::test]
    async fn dialogs_validate_kind_and_options() {
        let mut fx = Fixture::new();
        fx.state.pending_dialog = Some(PendingUiDialog {
            request: UiDialogRequest {
                request_id: "dlg-1".into(),
                kind: UiDialogKind::Select,
                title: "Pick".into(),
                message: None,
                options: vec!["a".into(), "b".into()],
                placeholder: None,
                prefill: None,
            },
            origin: DialogOrigin::Driver,
            selected: 0,
            text_input: String::new(),
        });
        let p = fx.params(ChatAction::Dialog {
            request_id: "dlg-1".into(),
            response: ChatDialogResponse::Value { value: "z".into() },
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::InvalidParams);
        assert!(fx.state.pending_dialog.is_some(), "invalid response keeps the dialog open");
        let p = fx.params(ChatAction::Dialog {
            request_id: "dlg-1".into(),
            response: ChatDialogResponse::Confirmed { confirmed: true },
        });
        assert!(fx.apply(p).await.is_err());
        let p = fx.params(ChatAction::Dialog {
            request_id: "dlg-1".into(),
            response: ChatDialogResponse::Value { value: "b".into() },
        });
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Resolved);
        assert!(fx.state.pending_dialog.is_none());
        assert_eq!(fx.rec.lock().unwrap().dialogs.len(), 1);
        assert!(fx.rec.lock().unwrap().dialogs[0].1.contains("\"b\""));
    }

    #[tokio::test]
    async fn snapshot_carries_thinking_tools_usage_and_subagents() {
        let mut fx = Fixture::new();
        let p = fx.params(submit("edit it", None));
        fx.apply(p).await.unwrap();
        let sid = fx.sid.clone();
        for evt in [
            RuntimeEvent::ThinkingDelta {
                text: "pondering".into(),
            },
            RuntimeEvent::ToolCall {
                id: "t1".into(),
                title: "edit".into(),
                kind: Some("edit".into()),
                status: ToolCallStatus::Completed,
                input: Some(serde_json::json!({"path":"src/a.rs","oldText":"a","newText":"b"})),
                output: Some("ok".into()),
                images: vec![],
            },
            RuntimeEvent::TextDelta {
                text: "Done.".into(),
            },
            RuntimeEvent::Usage(hux_core::UsageStats {
                input_tokens: Some(10),
                output_tokens: Some(5),
                ..Default::default()
            }),
        ] {
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut fx.state,
                &mut fx.runtime,
                &fx.store,
                &sid,
            );
        }
        let snap = fx.snapshot();
        let kinds: Vec<&str> = snap
            .items
            .iter()
            .map(|i| match &i.body {
                ChatItemBody::User { .. } => "user",
                ChatItemBody::Assistant { .. } => "assistant",
                ChatItemBody::Tool { .. } => "tool",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["user", "assistant", "tool", "assistant"]);
        assert!(matches!(&snap.items[1].body, ChatItemBody::Assistant { thinking, .. } if thinking == "pondering"));
        assert!(matches!(&snap.items[2].body, ChatItemBody::Tool { edit: Some(e), .. } if e.path.as_deref() == Some("src/a.rs")));
        assert_eq!(snap.usage.input_tokens, 10);
        assert_eq!(snap.usage.output_tokens, 5);

        let json = serde_json::to_value(&snap).unwrap();
        assert_eq!(json["items"][2]["kind"], "tool");
        assert_eq!(json["items"][2]["edit"]["edits"][0]["new_text"], "b");
        assert_eq!(json["status"]["phase"], "working");
        assert_eq!(json["session"]["approval_mode"], "ask");
    }

    fn model(id: &str, name: &str) -> ModelInfo {
        ModelInfo {
            id: id.to_owned(),
            name: name.to_owned(),
            provider: None,
            context_window: Some(200_000),
            supports_reasoning: Some(true),
        }
    }

    fn with_catalog(fx: &mut Fixture) {
        fx.state.cached_models = vec![model("fake-1", "Fake One"), model("fake-2", "Fake Two")];
        fx.state.models_loaded = true;
        fx.state.available_thinking_levels = vec![
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ];
        fx.state
            .provider_models
            .insert("other".to_owned(), vec![model("router/big", "Other Big")]);
        fx.state.cached_providers = vec![hux_core::ProviderHealth {
            name: "other".into(),
            driver: "acp".into(),
            binary: "other".into(),
            installed: true,
            resolved_path: None,
            description: None,
        }];
    }

    fn command(name: &str, args: Option<&str>) -> ChatAction {
        ChatAction::Command {
            name: name.to_owned(),
            args: args.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn refresh_replaces_loaded_models_and_ignores_empty_or_stale_replies() {
        let mut fx = Fixture::new();
        with_catalog(&mut fx);
        refresh_catalog(&fx.config, &fx.factory, &fx.cwd, &fx.state, &mut fx.runtime, false);
        assert!(fx.runtime.catalog.pending.is_empty());
        let (provider, _) = fx.runtime.models_rx.take().unwrap().await.unwrap();
        assert_eq!(provider.as_deref(), Some("fake"));
        let fresh = vec![model("new", "New")];
        apply_model_refresh(&mut fx.state, &fx.store, &fx.cwd, provider.clone(), fresh.clone());
        apply_model_refresh(&mut fx.state, &fx.store, &fx.cwd, provider, vec![]);
        apply_model_refresh(&mut fx.state, &fx.store, &fx.cwd, Some("other".into()), vec![model("late", "Late")]);
        assert_eq!(fx.state.cached_models, fresh);
        let controls = fx.snapshot().controls.unwrap();
        assert!(controls.model.options.iter().any(|m| m.value == "fake:new"));
        assert_eq!(controls.model.current.as_deref(), Some("fake:fake-1"));
    }

    #[tokio::test]
    async fn controls_advertise_models_thinking_and_safe_commands() {
        let mut fx = Fixture::new();
        with_catalog(&mut fx);
        let snap = fx.snapshot();
        assert!(
            snap.capabilities.set_model
                && snap.capabilities.set_thinking
                && snap.capabilities.commands
        );
        let controls = snap
            .controls
            .clone()
            .expect("full snapshots carry controls");
        assert_eq!(controls.rev, snap.revision);
        assert_eq!(controls.model.current.as_deref(), Some("fake:fake-1"));
        let values: Vec<&str> = controls
            .model
            .options
            .iter()
            .map(|o| o.value.as_str())
            .collect();
        assert_eq!(values, ["fake:fake-1", "fake:fake-2", "other:router/big"]);
        let other = &controls.model.options[2];
        assert_eq!(other.switch, hux_core::chat::ChatModelSwitch::Handoff);
        assert_eq!(other.group.as_deref(), Some("router"));
        assert_eq!(other.label, "big");
        assert!(controls.model.options[0].active);
        assert_eq!(
            controls.model.options[1].switch,
            hux_core::chat::ChatModelSwitch::InPlace
        );
        assert_eq!(controls.model.options[1].context_window, Some(200_000));
        assert_eq!(controls.thinking.current, "medium");
        assert_eq!(controls.thinking.levels, ["low", "medium", "high"]);
        let names: Vec<&str> = controls.commands.iter().map(|c| c.name.as_str()).collect();
        for allowed in [
            "model", "thinking", "compact", "session", "new", "name", "hotkeys",
        ] {
            assert!(names.contains(&allowed), "{allowed} advertised");
        }
        for denied in [
            "settings", "approval", "quit", "fork", "resume", "copy", "theme", "provider", "mcp",
        ] {
            assert!(!names.contains(&denied), "{denied} must not be advertised");
        }
        let session = controls
            .commands
            .iter()
            .find(|c| c.name == "session")
            .unwrap();
        assert!(session.aliases.iter().any(|a| a == "stats"));
        assert!(!session.idle_only);
        assert!(
            controls
                .commands
                .iter()
                .find(|c| c.name == "compact")
                .unwrap()
                .idle_only
        );
        let wire = serde_json::to_value(&controls).unwrap();
        assert_eq!(wire["model"]["options"][1]["switch"], "in_place");
        assert_eq!(wire["commands"][0]["args"], "required");

        // Unchanged deltas omit controls; a thinking change re-sends them.
        let rev = snap.revision;
        let delta = |fx: &mut Fixture, since: u64| {
            fx.chat.sync(&fx.state);
            fx.chat
                .snapshot(
                    &fx.state,
                    "pane",
                    &ChatSnapshotParams {
                        epoch: Some(fx.chat.epoch().to_owned()),
                        since_revision: Some(since),
                        ..ChatSnapshotParams::default()
                    },
                )
                .unwrap()
        };
        let d = delta(&mut fx, rev);
        assert!(d.unchanged && d.controls.is_none());
        fx.state
            .items
            .push(TranscriptItem::User { text: "hi".into() });
        let d = delta(&mut fx, rev);
        assert!(
            !d.full && d.controls.is_none(),
            "item-only change leaves controls out"
        );
        let rev = d.revision;
        fx.state.thinking_level = ThinkingLevel::High;
        let d = delta(&mut fx, rev);
        assert_eq!(d.controls.unwrap().thinking.current, "high");

        // Provider-native commands are advertised only when the driver runs them natively.
        fx.state.dynamic_commands.push(menu::MenuItem {
            value: "review".into(),
            label: "review".into(),
            badge: Some("[extension]".into()),
            description: Some("Review the diff".into()),
            detail: None,
            is_active: false,
            extra_search: String::new(),
            accepts_arg: true,
        });
        let hints = |native| chat::ControlHints {
            native_commands: native,
            ..Default::default()
        };
        assert!(
            chat::find_command(&chat::remote_commands(&fx.state, &hints(false)), "review")
                .is_none()
        );
        let cmds = chat::remote_commands(&fx.state, &hints(true));
        let review = chat::find_command(&cmds, "review").unwrap();
        assert_eq!(review.source, "provider");
        assert!(review.idle_only);
    }

    #[tokio::test]
    async fn set_model_switches_in_place_and_rejects_unoffered_or_busy() {
        let mut fx = Fixture::new();
        with_catalog(&mut fx);
        fx.snapshot();
        let p = fx.params(ChatAction::SetModel {
            model: "fake:fake-9".into(),
        });
        assert_eq!(
            fx.apply(p).await.unwrap_err().reason,
            ChatErrorReason::InvalidParams
        );
        let p = fx.params(ChatAction::SetModel {
            model: "fake-2".into(),
        });
        assert_eq!(
            fx.apply(p).await.unwrap_err().reason,
            ChatErrorReason::InvalidParams
        );
        assert_eq!(fx.rec.lock().unwrap().models, Vec::<String>::new());

        let p = fx.params(ChatAction::SetModel {
            model: "fake:fake-2".into(),
        });
        let r = fx.apply(p.clone()).await.unwrap();
        assert_eq!(r.outcome, ChatActionOutcome::Applied);
        assert_eq!(r.notice.as_deref(), Some("Model: fake-2"));
        assert!(r.next_session_id.is_none());
        assert_eq!(fx.rec.lock().unwrap().models, ["fake-2"]);
        assert_eq!(fx.state.model.as_deref(), Some("fake-2"));
        let snap = fx.snapshot();
        assert_eq!(snap.session.model.as_deref(), Some("fake-2"));
        assert_eq!(
            snap.controls.unwrap().model.current.as_deref(),
            Some("fake:fake-2")
        );
        // Retry: stored result, no second driver call.
        assert!(fx.apply(p).await.unwrap().duplicate);
        assert_eq!(fx.rec.lock().unwrap().models.len(), 1);

        // The `/model` command takes the same validated path.
        let p = fx.params(command("model", Some("fake:fake-1")));
        assert_eq!(
            fx.apply(p).await.unwrap().outcome,
            ChatActionOutcome::Applied
        );
        assert_eq!(fx.rec.lock().unwrap().models, ["fake-2", "fake-1"]);

        fx.state.streaming = true;
        let p = fx.params(ChatAction::SetModel {
            model: "fake:fake-2".into(),
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::Busy);
        assert_eq!(fx.rec.lock().unwrap().models.len(), 2);
    }

    #[tokio::test]
    async fn cross_provider_model_hands_off_and_reports_failure() {
        let mut fx = Fixture::new();
        with_catalog(&mut fx);
        fx.config.providers.insert(
            "other".to_owned(),
            hux_core::ProviderConfig {
                driver: DriverKind::Acp,
                command: vec!["other".to_owned()],
                env: std::collections::BTreeMap::new(),
                model: None,
                description: None,
                enabled: Some(true),
            },
        );
        fx.snapshot();
        // The test factory refuses to start providers: the handoff fails explicitly and the
        // live session is untouched.
        let before = fx.sid.clone();
        let p = fx.params(ChatAction::SetModel {
            model: "other:router/big".into(),
        });
        let err = fx.apply(p).await.unwrap_err();
        assert_eq!(err.reason, ChatErrorReason::CommandFailed);
        assert!(err.detail.contains("Model switch failed"), "{}", err.detail);
        assert_eq!(fx.state.session_id, before);
        assert_eq!(fx.state.provider, "fake");
    }

    #[tokio::test]
    async fn set_thinking_uses_advertised_levels_and_works_mid_turn() {
        let mut fx = Fixture::new();
        with_catalog(&mut fx);
        fx.snapshot();
        let p = fx.params(ChatAction::SetThinking {
            level: "xhigh".into(),
        });
        let err = fx.apply(p).await.unwrap_err();
        assert_eq!(err.reason, ChatErrorReason::InvalidParams);
        assert!(err.detail.contains("low, medium, high"));
        let p = fx.params(ChatAction::SetThinking {
            level: "nonsense".into(),
        });
        assert_eq!(
            fx.apply(p).await.unwrap_err().reason,
            ChatErrorReason::InvalidParams
        );

        fx.state.streaming = true;
        let p = fx.params(ChatAction::SetThinking {
            level: "high".into(),
        });
        let r = fx.apply(p).await.unwrap();
        assert_eq!(r.outcome, ChatActionOutcome::Applied);
        assert_eq!(r.notice.as_deref(), Some("Thinking level: high"));
        assert_eq!(fx.state.thinking_level, ThinkingLevel::High);
        assert_eq!(fx.rec.lock().unwrap().thinking, [ThinkingLevel::High]);
        assert_eq!(fx.snapshot().session.thinking_level, "high");
    }

    #[tokio::test]
    async fn commands_run_through_tui_handlers_and_unsupported_fail_explicitly() {
        let mut fx = Fixture::new();
        with_catalog(&mut fx);
        fx.snapshot();
        for name in [
            "settings",
            "approval",
            "mode",
            "quit",
            "fork",
            "resume",
            "frobnicate",
            "copy",
        ] {
            let p = fx.params(command(name, Some("yolo")));
            let err = fx.apply(p).await.unwrap_err();
            assert_eq!(err.reason, ChatErrorReason::UnsupportedCommand, "{name}");
        }
        assert_eq!(fx.state.approval, ApprovalMode::Ask);
        assert_eq!(
            fx.rec.lock().unwrap().prompts,
            Vec::<String>::new(),
            "nothing became a prompt"
        );

        let p = fx.params(command("session", Some("extra")));
        assert_eq!(
            fx.apply(p).await.unwrap_err().reason,
            ChatErrorReason::InvalidParams
        );
        let p = fx.params(command("handoff", None));
        assert_eq!(
            fx.apply(p).await.unwrap_err().reason,
            ChatErrorReason::InvalidParams
        );

        let p = fx.params(command("STATS", None));
        assert_eq!(
            fx.apply(p).await.unwrap().outcome,
            ChatActionOutcome::Applied
        );
        assert!(matches!(
            fx.state.items.last(),
            Some(TranscriptItem::System { text, .. }) if text.starts_with("Session\n")
        ));

        let p = fx.params(command("compact", Some("keep the API notes")));
        let r = fx.apply(p).await.unwrap();
        assert_eq!(r.outcome, ChatActionOutcome::Applied);
        assert_eq!(
            fx.rec.lock().unwrap().compacts,
            [Some("keep the API notes".to_owned())]
        );

        let p = fx.params(command("name", Some("Native picker work")));
        let r = fx.apply(p).await.unwrap();
        assert_eq!(
            r.notice.as_deref(),
            Some("Session renamed to 'Native picker work'")
        );
        assert_eq!(fx.state.session_name.as_deref(), Some("Native picker work"));

        // Idle-only commands are refused mid-turn; read-only ones still run.
        fx.state.streaming = true;
        let p = fx.params(command("compact", None));
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::Busy);
        let p = fx.params(command("session", None));
        assert!(fx.apply(p).await.is_ok());
        assert_eq!(fx.rec.lock().unwrap().compacts.len(), 1);
    }

    #[tokio::test]
    async fn submit_stays_literal_for_slash_and_bang_text() {
        let mut fx = Fixture::new();
        with_catalog(&mut fx);
        let p = fx.params(submit("/model fake:fake-2", None));
        assert_eq!(
            fx.apply(p).await.unwrap().outcome,
            ChatActionOutcome::Started
        );
        assert_eq!(fx.rec.lock().unwrap().prompts, ["/model fake:fake-2"]);
        assert_eq!(fx.rec.lock().unwrap().models, Vec::<String>::new());
        assert_eq!(fx.state.model.as_deref(), Some("fake-1"));
    }

    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([x as u8, y as u8, 128]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn image_input(bytes: &[u8], name: Option<&str>) -> hux_core::chat::ChatImageInput {
        hux_core::chat::ChatImageInput {
            mime_type: "image/png".into(),
            data_base64: crate::selection::encode_base64(bytes),
            name: name.map(Into::into),
        }
    }

    fn with_upload_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hux-chat-up-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::chat_images::TEST_UPLOAD_DIR.with(|d| *d.borrow_mut() = Some(dir.clone()));
        dir
    }

    #[tokio::test]
    async fn compose_images_survive_conversation_projection() {
        let dir = with_upload_dir();
        let path = dir.join("screenshot-123.jpg");
        std::fs::write(&path, png_bytes(64, 48)).unwrap();
        let prompt = format!("{}\nreview this", path.display());
        let mut fx = Fixture::new();
        let p = fx.params(command("conversation", None));
        fx.apply(p).await.unwrap();
        submit_prompt_with_named_images(
            &prompt, &prompt, chat_images::compose_images(std::slice::from_ref(&path)),
            Vec::new(), false,
            &fx.config, &fx.factory, &fx.cwd, &fx.store, &fx.sid, &mut fx.state, &mut fx.runtime,
        ).await;
        fx.state.conversation_sync();
        let snap = fx.snapshot();
        assert!(snap.conversation);
        let images = snapshot_images(&snap, true);
        assert_eq!(images[0][0].path.as_deref(), path.to_str());
        assert!(images[0][0].thumbnail.is_some());
        assert_eq!(fx.rec.lock().unwrap().prompts, [prompt]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn submit_images_delivers_every_image_and_snapshots_thumbnails() {
        let dir = with_upload_dir();
        let mut fx = Fixture::new();
        fx.rec.lock().unwrap().images_supported = true;
        fx.chat.image_prompts = true;
        assert!(fx.snapshot().capabilities.images);
        let wide = png_bytes(2400, 1200);
        let small = png_bytes(64, 48);
        let p = fx.params(ChatAction::SubmitImages {
            text: "compare these".into(),
            images: vec![
                image_input(&wide, Some("wide.png")),
                image_input(&small, None),
            ],
        });
        let r = fx.apply(p).await.unwrap();
        assert_eq!(r.outcome, ChatActionOutcome::Started);
        assert!(fx.state.streaming);

        let rec = fx.rec.lock().unwrap();
        assert!(rec.prompts.is_empty(), "never reduced to a text prompt");
        let (prompt, sent) = rec.image_prompts[0].clone();
        assert_eq!(sent.len(), 2);
        assert!(prompt.starts_with("compare these\n\n"));
        // The oversized image was normalized for the provider; the small one passed through.
        let big = crate::images::decode_base64(&sent[0].1).unwrap();
        assert_eq!(image::load_from_memory(&big).unwrap().width(), 2000);
        assert_eq!(crate::images::decode_base64(&sent[1].1).unwrap(), small);
        drop(rec);
        // Originals are saved under Hux's upload dir and named in the prompt.
        let saved: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(saved.len(), 2);
        for entry in &saved {
            assert!(prompt.contains(entry.path().to_str().unwrap()));
        }

        let snap = fx.snapshot();
        let Some(ChatItemBody::User { images, text, .. }) = snap
            .items
            .iter()
            .rev()
            .map(|i| &i.body)
            .find(|b| matches!(b, ChatItemBody::User { .. }))
        else {
            panic!("user item");
        };
        assert!(text.starts_with("compare these"));
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].name.as_deref(), Some("wide.png"));
        assert_eq!(
            (images[0].width, images[0].height),
            (Some(2000), Some(1000))
        );
        let thumb = images[0].thumbnail.as_ref().unwrap();
        assert_eq!((thumb.width, thumb.height), (512, 256));
        assert!(images[1].thumbnail.is_some());
        assert!(images.iter().all(|i| i.path.is_some()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn submit_images_never_drops_queues_or_downgrades() {
        let dir = with_upload_dir();
        let mut fx = Fixture::new();
        let img = || vec![image_input(&png_bytes(8, 8), None)];
        // Provider without image support: refused, nothing sent or saved.
        let p = fx.params(ChatAction::SubmitImages {
            text: "x".into(),
            images: img(),
        });
        assert_eq!(
            fx.apply(p).await.unwrap_err().reason,
            ChatErrorReason::Unsupported
        );
        assert!(!fx.snapshot().capabilities.images);
        fx.rec.lock().unwrap().images_supported = true;
        // Bad content: whole action rejected with the failing index.
        let mut bad = img();
        bad.push(hux_core::chat::ChatImageInput {
            mime_type: "image/jpeg".into(),
            data_base64: crate::selection::encode_base64(&png_bytes(8, 8)),
            name: None,
        });
        let p = fx.params(ChatAction::SubmitImages {
            text: String::new(),
            images: bad,
        });
        let err = fx.apply(p).await.unwrap_err();
        assert_eq!(err.reason, ChatErrorReason::InvalidParams);
        assert!(err.detail.starts_with("images[1]"), "{}", err.detail);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // Busy: a running turn never steers images or hands them to a native text queue.
        let p = fx.params(submit("running", None));
        fx.apply(p).await.unwrap();
        let p = fx.params(ChatAction::SubmitImages {
            text: String::new(),
            images: img(),
        });
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        {
            let rec = fx.rec.lock().unwrap();
            assert!(
                rec.image_prompts.is_empty() && rec.steers.is_empty() && rec.follow_ups.is_empty()
            );
        }
        assert_eq!(fx.state.queued_followups.len(), 1);
        // Invalid or unsupported while busy: refused up front, nothing queued or saved.
        let saved = std::fs::read_dir(&dir).unwrap().count();
        let p = fx.params(ChatAction::SubmitImages {
            text: String::new(),
            images: vec![hux_core::chat::ChatImageInput {
                mime_type: "image/png".into(),
                data_base64: "bm90IGFuIGltYWdl".into(),
                name: None,
            }],
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::InvalidParams);
        fx.rec.lock().unwrap().images_supported = false;
        let p = fx.params(ChatAction::SubmitImages {
            text: String::new(),
            images: img(),
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::Unsupported);
        assert_eq!(fx.state.queued_followups.len(), 1);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), saved);
        // The queue is bounded.
        fx.rec.lock().unwrap().images_supported = true;
        for _ in 1..MAX_QUEUED_IMAGE_FOLLOWUPS {
            let p = fx.params(ChatAction::SubmitImages {
                text: String::new(),
                images: img(),
            });
            assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        }
        let p = fx.params(ChatAction::SubmitImages {
            text: String::new(),
            images: img(),
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::Busy);
        assert_eq!(fx.state.queued_followups.len(), MAX_QUEUED_IMAGE_FOLLOWUPS);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    impl Fixture {
        /// The provider finished its turn: run what is queued, as the event loop does.
        async fn finish_turn(&mut self) {
            self.state.streaming = false;
            let sid = self.sid.clone();
            drain_queued_turns(
                &self.config,
                &self.factory,
                &self.cwd,
                &self.store,
                &sid,
                &mut self.state,
                &mut self.runtime,
            )
            .await;
        }

        fn images_fixture() -> Self {
            let mut fx = Self::new();
            fx.rec.lock().unwrap().images_supported = true;
            fx.chat.image_prompts = true;
            fx
        }
    }

    #[tokio::test]
    async fn busy_submit_images_queue_in_order_and_send_once_when_idle() {
        let dir = with_upload_dir();
        let mut fx = Fixture::images_fixture();
        let caps = fx.snapshot().capabilities;
        assert!(caps.images && caps.queue_images);
        let p = fx.params(submit("first", None));
        fx.apply(p).await.unwrap();
        assert!(fx.state.streaming);

        // A text follow-up queued natively before the images keeps running first.
        let p = fx.params(submit("before", Some(ChatDelivery::FollowUp)));
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        assert_eq!(fx.rec.lock().unwrap().follow_ups, ["before"]);

        let shot = png_bytes(16, 12);
        let p = fx.params(ChatAction::SubmitImages {
            text: "  look at this  ".into(),
            images: vec![image_input(&shot, Some("shot.png")), image_input(&shot, None)],
        });
        let queued = fx.apply(p.clone()).await.unwrap();
        assert_eq!(queued.outcome, ChatActionOutcome::Queued);
        // A retried action id replays the stored result and queues nothing more.
        let dup = fx.apply(p).await.unwrap();
        assert!(dup.duplicate);
        assert_eq!(dup.outcome, ChatActionOutcome::Queued);
        assert_eq!(fx.state.queued_followups.len(), 1);

        // A later follow-up stays behind the images (locally, not on the provider's queue).
        let p = fx.params(submit("after", Some(ChatDelivery::FollowUp)));
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        assert_eq!(fx.rec.lock().unwrap().follow_ups, ["before"]);

        let snap = fx.snapshot();
        assert_eq!(snap.queue.follow_ups, ["[2 images] look at this", "after"]);
        assert_eq!(snap.queue.follow_up_images, [2, 0]);
        let json = serde_json::to_value(&snap.queue).unwrap();
        assert_eq!(json["follow_up_images"], serde_json::json!([2, 0]));
        assert!(fx.rec.lock().unwrap().image_prompts.is_empty(), "nothing sent mid-turn");

        // Idle: the images go out once, with their bytes, and start a turn.
        fx.finish_turn().await;
        assert!(fx.state.streaming);
        {
            let rec = fx.rec.lock().unwrap();
            assert_eq!(rec.image_prompts.len(), 1);
            let (prompt, sent) = &rec.image_prompts[0];
            assert!(prompt.starts_with("look at this\n\n"), "{prompt}");
            assert_eq!(sent.len(), 2);
            assert_eq!(crate::images::decode_base64(&sent[0].1).unwrap(), shot);
            assert_eq!(sent[0].0, "image/png");
            assert_eq!(rec.prompts.len(), 1, "never reduced to text");
        }
        let snap = fx.snapshot();
        assert_eq!(snap.queue.follow_ups, ["after"]);
        assert!(snap.queue.follow_up_images.is_empty());
        let user = snap
            .items
            .iter()
            .rev()
            .find_map(|i| match &i.body {
                ChatItemBody::User { images, .. } => Some(images.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(user.len(), 2);
        assert_eq!(user[0].name.as_deref(), Some("shot.png"));

        // Then the text follow-up, and nothing is ever sent twice.
        fx.finish_turn().await;
        fx.finish_turn().await;
        fx.finish_turn().await;
        let rec = fx.rec.lock().unwrap();
        assert_eq!(rec.image_prompts.len(), 1);
        assert_eq!(rec.prompts, ["first", "after"]);
        assert!(fx.state.queued_followups.is_empty());
        drop(rec);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn queued_images_survive_stop_and_modals_and_send_once() {
        let dir = with_upload_dir();
        let mut fx = Fixture::images_fixture();
        // The local shell also owns the turn, even without a provider stream.
        fx.state.running_bash = true;
        let p = fx.params(ChatAction::SubmitImages {
            text: "after shell".into(),
            images: vec![image_input(&png_bytes(4, 4), None)],
        });
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        fx.finish_turn().await;
        assert!(fx.rec.lock().unwrap().image_prompts.is_empty());
        fx.state.running_bash = false;
        fx.finish_turn().await;
        assert_eq!(fx.rec.lock().unwrap().image_prompts.len(), 1);
        fx.finish_turn().await;
        let mut fx = Fixture::images_fixture();
        // Behind an approval modal (no stream yet): queued, like text.
        fx.state.pending_approval = Some(ApprovalRequest {
            request_id: "ap".into(),
            title: "run".into(),
            tool_name: None,
            detail: None,
            raw_input: None,
            options: vec![],
        });
        let p = fx.params(ChatAction::SubmitImages {
            text: "blocked".into(),
            images: vec![image_input(&png_bytes(4, 4), None)],
        });
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        fx.state.pending_approval = None;
        fx.finish_turn().await;
        assert_eq!(fx.rec.lock().unwrap().image_prompts.len(), 1);
        assert!(fx.state.streaming);

        // Stop: queued text returns to the editor; images stay queued and go out once idle.
        let p = fx.params(ChatAction::SubmitImages {
            text: "keep".into(),
            images: vec![image_input(&png_bytes(4, 4), None)],
        });
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        let p = fx.params(submit("edit me", Some(ChatDelivery::FollowUp)));
        fx.apply(p).await.unwrap();
        let turn = fx.chat.turn();
        let p = fx.params(ChatAction::Cancel { turn });
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Cancelled);
        assert_eq!(fx.rec.lock().unwrap().interrupts, 1);
        assert_eq!(fx.state.editor.text, "edit me");
        assert_eq!(fx.snapshot().queue.follow_ups, ["[1 image] keep"]);
        assert_eq!(fx.rec.lock().unwrap().image_prompts.len(), 1);
        fx.finish_turn().await;
        fx.finish_turn().await;
        let rec = fx.rec.lock().unwrap();
        assert_eq!(rec.image_prompts.len(), 2);
        assert!(rec.image_prompts[1].0.starts_with("keep"));
        assert!(rec.prompts.is_empty());
        drop(rec);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn queued_images_report_provider_failure_without_retry_or_downgrade() {
        let dir = with_upload_dir();
        let mut fx = Fixture::images_fixture();
        let p = fx.params(submit("first", None));
        fx.apply(p).await.unwrap();
        for text in ["refused", "also refused"] {
            let p = fx.params(ChatAction::SubmitImages {
                text: text.into(),
                images: vec![image_input(&png_bytes(4, 4), None)],
            });
            assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Queued);
        }
        // Queued while the images are pending: must not jump ahead of them.
        let p = fx.params(submit("last", Some(ChatDelivery::FollowUp)));
        fx.apply(p).await.unwrap();

        // No additional event is needed to make progress after a refusal.
        fx.rec.lock().unwrap().reject_images = true;
        fx.finish_turn().await;
        assert!(fx.state.streaming);
        let errors = |fx: &Fixture| {
            fx.state
                .items
                .iter()
                .filter(|i| {
                    matches!(i, TranscriptItem::System { level: NoticeLevel::Error, text } if text.contains("image"))
                })
                .count()
        };
        assert_eq!(errors(&fx), 2);
        assert!(fx.state.queued_followups.is_empty());

        // The provider stopped taking images: never sent as text, reported once.
        let p = fx.params(ChatAction::SubmitImages {
            text: "unsupported".into(),
            images: vec![image_input(&png_bytes(4, 4), None)],
        });
        fx.apply(p).await.unwrap();
        {
            let mut rec = fx.rec.lock().unwrap();
            rec.reject_images = false;
            rec.images_supported = false;
        }
        fx.finish_turn().await;
        assert_eq!(errors(&fx), 3);
        let rec = fx.rec.lock().unwrap();
        assert!(rec.image_prompts.is_empty());
        assert_eq!(rec.prompts, ["first", "last"]);
        assert!(rec.prompts.iter().all(|p| !p.contains("unsupported")));
        drop(rec);
        assert!(fx.state.queued_followups.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn submit_images_reports_a_provider_refusal() {
        let dir = with_upload_dir();
        let mut fx = Fixture::new();
        {
            let mut rec = fx.rec.lock().unwrap();
            rec.images_supported = true;
            rec.reject_images = true;
        }
        let p = fx.params(ChatAction::SubmitImages {
            text: "see".into(),
            images: vec![image_input(&png_bytes(8, 8), None)],
        });
        let err = fx.apply(p).await.unwrap_err();
        assert_eq!(err.reason, ChatErrorReason::Rejected);
        assert!(err.detail.contains("image prompts"), "{}", err.detail);
        assert!(!fx.state.streaming);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn tool_images_carry_thumbnails_in_snapshots() {
        let mut fx = Fixture::new();
        fx.state.items.push(TranscriptItem::Tool {
            id: "t1".into(),
            title: "read".into(),
            kind: Some("read".into()),
            status: ToolCallStatus::Completed,
            input: None,
            output: Some("ok".into()),
            images: vec![hux_core::ImageAttachment {
                data: crate::selection::encode_base64(&png_bytes(900, 300)),
                mime_type: "image/png".into(),
                path: None,
            }],
        });
        let snap = fx.snapshot();
        let ChatItemBody::Tool { images, .. } = &snap.items.last().unwrap().body else {
            panic!("tool item");
        };
        assert_eq!((images[0].width, images[0].height), (Some(900), Some(300)));
        let t = images[0].thumbnail.as_ref().unwrap();
        assert_eq!((t.width, t.height), (512, 171));
        assert!(serde_json::to_vec(&snap).unwrap().len() < 200 * 1024);
    }

    impl Fixture {
        /// Wait for the next finished preview build and save it, as the event loop does.
        async fn save_next_preview(&mut self) {
            let done = tokio::time::timeout(Duration::from_secs(10), self.runtime.journal.previews.rx.recv())
                .await
                .expect("preview built")
                .unwrap();
            self.runtime.journal.previews.apply(done, &self.store);
        }

        /// A fresh process resuming this session: no live images, only the store.
        fn resumed_snapshot(&self) -> hux_core::chat::ChatSnapshot {
            let mut state = AppState::with_cwd(
                PathBuf::from("/tmp"),
                "fake".to_owned(),
                Some("fake-1".to_owned()),
                ApprovalMode::Ask,
                self.sid.clone(),
            );
            let restored = journal::restore_with_previews(&self.store, &self.sid).unwrap();
            state.items.extend_restored(restored.items, restored.images);
            let mut chat = chat::ChatPublisher::new();
            chat.sync(&state);
            chat.snapshot(&state, "pane", &ChatSnapshotParams::default()).unwrap()
        }
    }

    fn snapshot_images(snap: &hux_core::chat::ChatSnapshot, user: bool) -> Vec<Vec<hux_core::chat::ChatImageRef>> {
        snap.items
            .iter()
            .filter_map(|i| match &i.body {
                ChatItemBody::User { images, .. } if user => Some(images.clone()),
                ChatItemBody::Tool { images, .. } if !user => Some(images.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn delivered_user_and_tool_image_thumbnails_survive_resume() {
        let dir = with_upload_dir();
        let mut fx = Fixture::images_fixture();
        let wide = png_bytes(1200, 600);
        let p = fx.params(ChatAction::SubmitImages {
            text: "compare".into(),
            images: vec![image_input(&wide, Some("wide.png")), image_input(&png_bytes(30, 20), None)],
        });
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Started);
        fx.save_next_preview().await;
        let sid = fx.sid.clone();
        handle_runtime_event(
            RuntimeEvent::ToolCall {
                id: "shot-1".into(),
                title: "Screenshot".into(),
                kind: Some("read".into()),
                status: ToolCallStatus::Completed,
                input: None,
                output: Some("ok".into()),
                images: vec![hux_core::ImageAttachment {
                    data: crate::selection::encode_base64(&png_bytes(900, 300)),
                    mime_type: "image/png".into(),
                    path: None,
                }],
            },
            DialogOrigin::Driver,
            &mut fx.state,
            &mut fx.runtime,
            &fx.store,
            &sid,
        );
        fx.save_next_preview().await;
        handle_runtime_event(
            RuntimeEvent::TurnCompleted { stop_reason: StopReason::EndTurn, usage: None },
            DialogOrigin::Driver,
            &mut fx.state,
            &mut fx.runtime,
            &fx.store,
            &sid,
        );
        let live = fx.snapshot();

        let resumed = fx.resumed_snapshot();
        let (users, tools) = (snapshot_images(&resumed, true), snapshot_images(&resumed, false));
        assert_eq!(users, snapshot_images(&live, true), "user refs survive unchanged");
        assert_eq!(users[0][0].name.as_deref(), Some("wide.png"));
        assert!(users[0].iter().all(|r| r.thumbnail.is_some() && r.path.is_some()));
        assert_eq!(tools, snapshot_images(&live, false), "tool refs survive unchanged");
        let t = tools[0][0].thumbnail.as_ref().unwrap();
        assert_eq!((t.width, t.height), (512, 171));

        // Never in the provider prompt, the handoff context or ordinary readers.
        let thumb = &users[0][0].thumbnail.as_ref().unwrap().data_base64;
        let rec = fx.rec.lock().unwrap();
        assert!(rec.image_prompts.iter().all(|(p, _)| !p.contains(thumb.as_str())));
        drop(rec);
        assert!(!fx.store.build_handoff_context(&sid, 1 << 20).unwrap().contains("chat_images_v1"));
        assert!(fx.store.get_messages(&sid).unwrap().iter().all(|m| {
            m.meta.as_deref().is_none_or(|meta| !meta.contains("chat_images_v1"))
        }));
        // A new session never sees them.
        fx.sid = fx.store.create_session("Other", "fake", None, "/tmp", None).unwrap().id;
        assert!(fx.resumed_snapshot().items.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn refused_images_store_no_preview_and_tampered_previews_are_not_shown() {
        let dir = with_upload_dir();
        let mut fx = Fixture::images_fixture();
        fx.rec.lock().unwrap().reject_images = true;
        let p = fx.params(ChatAction::SubmitImages {
            text: "refused".into(),
            images: vec![image_input(&png_bytes(8, 8), None)],
        });
        assert!(fx.apply(p).await.is_err());
        tokio::task::yield_now().await;
        assert!(fx.runtime.journal.previews.rx.try_recv().is_err(), "nothing built for an undelivered prompt");
        let resumed = fx.resumed_snapshot();
        assert!(snapshot_images(&resumed, true).iter().all(Vec::is_empty));

        // Malformed or stale stored refs: bogus thumbnails, foreign paths, oversized claims.
        fx.rec.lock().unwrap().reject_images = false;
        let p = fx.params(ChatAction::SubmitImages {
            text: "later".into(),
            images: vec![image_input(&png_bytes(8, 8), Some("ok.png"))],
        });
        fx.apply(p).await.unwrap();
        let built = tokio::time::timeout(Duration::from_secs(10), fx.runtime.journal.previews.rx.recv())
            .await
            .unwrap()
            .unwrap();
        drop(built); // replace with a tampered preview for the same row
        let turn = fx.runtime.journal.turn_id().unwrap().to_owned();
        let text = match fx.state.items.iter().rev().find(|i| matches!(i, TranscriptItem::User { .. })) {
            Some(TranscriptItem::User { text }) => text.clone(),
            _ => unreachable!(),
        };
        let bogus = hux_core::chat::ChatImageRef {
            mime_type: "image/png".into(),
            path: Some("/etc/passwd".into()),
            name: Some("../x".into()),
            width: Some(999_999),
            height: Some(1),
            bytes: Some(1),
            thumbnail: Some(hux_core::chat::ChatThumbnail {
                mime_type: "image/png".into(),
                data_base64: crate::selection::encode_base64(b"not a png"),
                width: 8,
                height: 8,
            }),
            thumbnail_omitted: None,
        };
        let target = hux_core::store::previews::PreviewTarget::User {
            session_id: fx.sid.clone(),
            turn_id: turn,
            content: text,
        };
        assert!(fx.store.save_chat_images(&target, &[bogus]).unwrap());
        let refs = snapshot_images(&fx.resumed_snapshot(), true).concat();
        assert_eq!(refs.len(), 1);
        let r = &refs[0];
        assert!(r.thumbnail.is_none() && r.path.is_none() && r.name.is_none() && r.width.is_none());
        assert_eq!(r.thumbnail_omitted, Some(hux_core::chat::ChatThumbnailOmitted::Undecodable));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn rate_limit_block_allows_model_switch_and_manual_submit_while_idle() {
        let mut fx = Fixture::new();
        with_catalog(&mut fx);
        fx.snapshot();

        // Simulate a turn ending with a blocking 429 rate-limit error.
        fx.state.rate_limit_blocked = true;
        fx.runtime.turn_blocked_by_error = true;
        fx.state.queued_followups.push(QueuedFollowUp::Text("queued before switch".into()));
        assert_eq!(fx.snapshot().status.phase, ChatPhase::Blocked);
        assert!(fx.snapshot().status.rate_limited);

        // Switching models while rate-limited (and idle) must succeed and clear the rate-limit block.
        let p = fx.params(ChatAction::SetModel {
            model: "fake:fake-2".into(),
        });
        let r = fx.apply(p).await.unwrap();
        assert_eq!(r.outcome, ChatActionOutcome::Applied);
        assert_eq!(fx.state.model.as_deref(), Some("fake-2"));
        assert!(!fx.state.rate_limit_blocked);
        assert!(!fx.runtime.turn_blocked_by_error);
        assert_eq!(fx.snapshot().status.phase, ChatPhase::Idle);

        // Now queued follow-ups drain cleanly onto the new model.
        drain_queued_turns(
            &fx.config,
            &fx.factory,
            &fx.cwd,
            &fx.store,
            &fx.sid,
            &mut fx.state,
            &mut fx.runtime,
        )
        .await;
        assert!(fx.state.streaming);
        assert_eq!(fx.rec.lock().unwrap().prompts, ["queued before switch"]);
        fx.finish_turn().await;

        // Sending a manual prompt while idle-after-rate-limit sends immediately and clears the block.
        fx.state.rate_limit_blocked = true;
        let p = fx.params(submit("try again", None));
        let r = fx.apply(p).await.unwrap();
        assert_eq!(r.outcome, ChatActionOutcome::Started);
        assert!(!fx.state.rate_limit_blocked);
        assert!(fx.state.streaming);
        fx.finish_turn().await;

        // An actual approval modal must still block SetModel.
        fx.state.pending_approval = Some(approval_request());
        let p = fx.params(ChatAction::SetModel {
            model: "fake:fake-1".into(),
        });
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::Busy);
    }

    /// Answers presenter calls from a script; everything else about the session is real.
    struct PresenterFactory {
        replies: StdMutex<Vec<std::result::Result<&'static str, &'static str>>>,
        seen: Arc<StdMutex<Vec<(Vec<String>, SessionStartOptions, String)>>>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct PresenterSession {
        reply: std::result::Result<&'static str, &'static str>,
        tx: mpsc::UnboundedSender<RuntimeEvent>,
        seen: Arc<StdMutex<Vec<(Vec<String>, SessionStartOptions, String)>>>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl DriverSession for PresenterSession {
        fn provider_name(&self) -> &'static str {
            "pi"
        }
        fn native_session_id(&self) -> Option<String> {
            None
        }
        fn current_model(&self) -> Option<String> {
            None
        }
        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }
        async fn send_prompt(&self, prompt: &str) -> Result<()> {
            self.seen.lock().unwrap().last_mut().unwrap().2 = prompt.to_owned();
            let stop_reason = match self.reply {
                Ok("HANG") => return Ok(()),
                Ok("TOOL") => {
                    let _ = self.tx.send(RuntimeEvent::ToolCall {
                        id: "t".into(),
                        title: "bash".into(),
                        kind: None,
                        status: ToolCallStatus::InProgress,
                        input: None,
                        output: None,
                        images: Vec::new(),
                    });
                    StopReason::EndTurn
                }
                Ok(text) => {
                    let _ = self.tx.send(RuntimeEvent::TextDelta { text: text.into() });
                    StopReason::EndTurn
                }
                Err(message) => {
                    let _ = self.tx.send(RuntimeEvent::TextDelta { text: "half a rep".into() });
                    let _ = self.tx.send(RuntimeEvent::Error { message: message.into(), fatal: false });
                    StopReason::Error
                }
            };
            let _ = self.tx.send(RuntimeEvent::TurnCompleted { stop_reason, usage: None });
            Ok(())
        }
        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }
        async fn set_model(&self, _model: &str) -> Result<()> {
            Ok(())
        }
        async fn respond_approval(&self, _id: &str, _d: ApprovalDecision) -> Result<()> {
            Ok(())
        }
        async fn close(&self) -> Result<()> {
            self.closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl DriverFactory for PresenterFactory {
        async fn start(
            &self,
            _provider_name: &str,
            cfg: &hux_core::ProviderConfig,
            opts: SessionStartOptions,
        ) -> Result<(Arc<dyn DriverSession>, mpsc::UnboundedReceiver<RuntimeEvent>)> {
            let reply = self.replies.lock().unwrap().remove(0);
            self.seen.lock().unwrap().push((cfg.command.clone(), opts, String::new()));
            let (tx, rx) = mpsc::unbounded_channel();
            let (seen, closed) = (self.seen.clone(), self.closed.clone());
            Ok((Arc::new(PresenterSession { reply, tx, seen, closed }), rx))
        }
    }

    impl Fixture {
        fn event(&mut self, event: RuntimeEvent) {
            let sid = self.sid.clone();
            handle_runtime_event(
                event, DialogOrigin::Driver, &mut self.state, &mut self.runtime, &self.store, &sid,
            );
        }

        fn agent_replies(&mut self, text: &str) {
            self.event(RuntimeEvent::ThinkingDelta { text: "PRIVATE".into() });
            self.event(RuntimeEvent::TextDelta { text: text.into() });
            self.event(RuntimeEvent::TurnCompleted { stop_reason: StopReason::EndTurn, usage: None });
        }

        /// One presenter round trip, as the event loop does it.
        async fn present(&mut self) {
            drive_conversation(&self.config, &self.factory, &mut self.state);
            let conversation = self.state.conversation.as_deref_mut().unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(5), conversation.next_reply())
                .await
                .expect("presenter answered");
            self.state.conversation_deliver(reply);
        }

        fn assistant_texts(&mut self) -> Vec<String> {
            self.snapshot()
                .items
                .into_iter()
                .filter_map(|i| match i.body {
                    ChatItemBody::Assistant { text, thinking, .. } => {
                        assert!(self.state.shown_conversation().is_none() || thinking.is_empty());
                        Some(text)
                    }
                    ChatItemBody::Tool { .. } => {
                        assert!(self.state.shown_conversation().is_none(), "tool shown");
                        None
                    }
                    _ => None,
                })
                .collect()
        }
    }

    #[tokio::test]
    async fn conversation_mode_presents_in_chat_and_tui_and_keeps_the_full_record() {
        let mut fx = Fixture::new();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        fx.factory = Arc::new(PresenterFactory {
            replies: StdMutex::new(vec![
                Ok("It leaked file handles in `watch.rs`; fixed."),
                Err("503 overloaded"),
                Ok("TOOL"),
            ]),
            seen: seen.clone(),
            closed: closed.clone(),
        });
        let full = format!("The leak was in `watch.rs`: handles were never closed. Fixed. {}", "More on that. ".repeat(40));

        // Off by default: nothing changes and /details isn't offered.
        assert!(fx.state.conversation.is_none());
        let snap = fx.snapshot();
        let commands: Vec<_> = snap.controls.unwrap().commands.into_iter().map(|c| c.name).collect();
        assert!(commands.contains(&"conversation".to_owned()) && !commands.contains(&"details".to_owned()));

        // Turning it on keeps the native draft: the change of epoch is announced.
        let p = fx.params(command("conversation", None));
        let r = fx.apply(p).await.unwrap();
        assert_eq!(r.outcome, ChatActionOutcome::SessionChanged);
        assert_eq!(r.next_epoch.as_deref(), Some(fx.chat.epoch()));
        assert_eq!(fx.state.conversation.as_ref().unwrap().presenter.model.as_deref(), Some("ai-router/gpt-6-luna"));

        let p = fx.params(submit("why does memory grow?", None));
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::Started);
        fx.event(RuntimeEvent::ToolCall {
            id: "t1".into(),
            title: "bash".into(),
            kind: Some("bash".into()),
            status: ToolCallStatus::Completed,
            input: Some(serde_json::json!({"command": "cat /etc/SECRET"})),
            output: Some("SECRET".into()),
            images: Vec::new(),
        });
        fx.agent_replies(&full);
        let snap = fx.snapshot();
        assert!(snap.conversation);
        assert!(snap.items.iter().any(|i| i.sent_at.is_some()));
        assert_eq!(snap.status.phase, ChatPhase::Working, "still answering, as far as the user can tell");
        assert!(!snap.status.streaming && !snap.capabilities.cancel);
        fx.present().await;
        assert_eq!(fx.snapshot().status.phase, ChatPhase::Idle);
        assert_eq!(fx.assistant_texts(), ["It leaked file handles in `watch.rs`; fixed."]);
        {
            let seen = seen.lock().unwrap();
            let (command, opts, prompt) = &seen[0];
            assert!(opts.ephemeral && opts.require_model && opts.mcp_servers.is_empty());
            assert_eq!(opts.approval, ApprovalMode::Plan);
            assert_ne!(opts.cwd, fx.cwd.join("project"));
            assert!(command.contains(&"--no-context-files".to_owned()) && command.contains(&"--no-mcp".to_owned()));
            assert!(prompt.contains("why does memory grow?") && prompt.contains("handles were never closed"));
            assert!(!prompt.contains("SECRET") && !prompt.contains("PRIVATE"), "{prompt}");
        }

        // The terminal shows the same thing, and /details shows everything.
        let screen = render_state_to_ansi(&mut fx.state, 100, 40);
        assert!(screen.contains("It leaked file handles") && !screen.contains("SECRET"), "{screen}");
        let p = fx.params(command("details", None));
        assert_eq!(fx.apply(p).await.unwrap().outcome, ChatActionOutcome::SessionChanged);
        let snap = fx.snapshot();
        assert!(snap.items.iter().any(|i| matches!(i.body, ChatItemBody::Tool { .. })));
        assert_eq!(fx.assistant_texts().last().unwrap(), &full);
        let p = fx.params(command("details", None));
        fx.apply(p).await.unwrap();
        // The saved session and what the main agent is sent are the originals.
        let saved = fx.store.get_messages(&fx.sid).unwrap();
        assert!(saved.iter().any(|m| m.content == full));
        assert_eq!(fx.rec.lock().unwrap().prompts, ["why does memory grow?"]);

        // Model error, then an attempted tool call: both show the agent's own reply.
        for round in 1..=2 {
            let p = fx.params(submit("and now?", None));
            fx.apply(p).await.unwrap();
            fx.agent_replies(&full);
            fx.present().await;
            assert_eq!(fx.assistant_texts()[round], full.trim());
        }
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 3, "every child closed");

        // Off again: the usual view, with nothing lost.
        let p = fx.params(command("conversation", Some("off")));
        fx.apply(p).await.unwrap();
        assert!(fx.state.conversation.is_none());
        assert_eq!(fx.assistant_texts().len(), 3);
    }

    #[tokio::test]
    async fn conversation_mode_still_asks_for_approval_and_stops_cleanly() {
        let mut fx = Fixture::new();
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        fx.factory = Arc::new(PresenterFactory {
            replies: StdMutex::new(vec![Ok("HANG")]),
            seen: Arc::default(),
            closed: closed.clone(),
        });
        fx.config.conversation.ack_after_secs = 0;
        // Only providers that can run without tools may present.
        let p = fx.params(command("conversation", Some("codex:gpt off")));
        assert_eq!(fx.apply(p).await.unwrap_err().reason, ChatErrorReason::CommandFailed);
        assert!(fx.state.conversation.is_none());
        let p = fx.params(command("conversation", Some("pi:ai-router/claude-haiku-5-5 off")));
        fx.apply(p).await.unwrap();

        let p = fx.params(submit("deploy", None));
        fx.apply(p).await.unwrap();
        fx.event(RuntimeEvent::TextDelta { text: "Checking the release notes before the deploy.".into() });
        fx.event(RuntimeEvent::ToolCall {
            id: "t".into(), title: "read".into(), kind: None, status: ToolCallStatus::InProgress,
            input: None, output: None, images: Vec::new(),
        });
        drive_conversation(&fx.config, &fx.factory, &mut fx.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 0, "an update is being written");

        // The approval is shown exactly as usual, and the pending update is dropped.
        fx.event(RuntimeEvent::ApprovalRequested(approval_request()));
        drive_conversation(&fx.config, &fx.factory, &mut fx.state);
        let snap = fx.snapshot();
        assert_eq!(snap.status.phase, ChatPhase::Blocked);
        let pending = snap.pending.approval.unwrap();
        assert_eq!(pending.request_id, approval_request().request_id);
        tokio::time::timeout(Duration::from_secs(5), async {
            while closed.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled presenter is closed");

        fx.state.pending_approval = None;
        let turn = fx.chat.turn();
        let p = fx.params(ChatAction::Cancel { turn });
        fx.apply(p).await.unwrap();
        fx.event(RuntimeEvent::TurnCompleted { stop_reason: StopReason::Cancelled, usage: None });
        drive_conversation(&fx.config, &fx.factory, &mut fx.state);
        let snap = fx.snapshot();
        assert_eq!(snap.status.phase, ChatPhase::Idle);
        assert!(matches!(&snap.items.last().unwrap().body, ChatItemBody::Notice { text, .. } if text == "Stopped."));
        assert!(fx.assistant_texts().is_empty());
    }
}
