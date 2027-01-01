use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

/// Normalized permission / approval policy across all wrapped CLIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    /// Prompt the user before mutating tools or shell commands.
    #[default]
    Ask,
    /// Auto-approve file edits; prompt for shell/destructive commands where supported.
    AutoEdit,
    /// Auto-approve all tool calls without prompting.
    Yolo,
    /// Read-only / planning mode where mutating actions are denied or restricted.
    Plan,
}

impl ApprovalMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AutoEdit => "auto-edit",
            Self::Yolo => "yolo",
            Self::Plan => "plan",
        }
    }
}

impl std::fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ApprovalMode {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" | "default" => Ok(Self::Ask),
            "auto-edit" | "auto_edit" | "accept-edits" | "acceptedits" => Ok(Self::AutoEdit),
            "yolo" | "auto" | "bypass" | "full-access" => Ok(Self::Yolo),
            "plan" | "read-only" | "readonly" => Ok(Self::Plan),
            other => Err(CoreError::Config(format!(
                "invalid approval mode '{other}' (expected ask, auto-edit, yolo, or plan)"
            ))),
        }
    }
}

/// Reasoning / thinking depth matching Pi's thinking levels, mapped per driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    /// Standard levels offered by default when a driver does not advertise a custom list.
    #[must_use]
    pub const fn standard() -> &'static [Self] {
        &[
            Self::Off,
            Self::Minimal,
            Self::Low,
            Self::Medium,
            Self::High,
        ]
    }

    /// All supported Pi thinking levels in ascending order.
    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[
            Self::Off,
            Self::Minimal,
            Self::Low,
            Self::Medium,
            Self::High,
            Self::Xhigh,
            Self::Max,
        ]
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Off => "No reasoning",
            Self::Minimal => "Very brief reasoning (~1k tokens)",
            Self::Low => "Light reasoning (~2k tokens)",
            Self::Medium => "Moderate reasoning (~8k tokens)",
            Self::High => "Deep reasoning (~16k tokens)",
            Self::Xhigh => "Extra-deep reasoning (~32k tokens)",
            Self::Max => "Maximum reasoning budget",
        }
    }

    /// Return the next thinking level in `levels`, wrapping around.
    #[must_use]
    pub fn next_in(self, levels: &[Self]) -> Self {
        if levels.is_empty() {
            return self;
        }
        match levels.iter().position(|&l| l == self) {
            Some(idx) => levels[(idx + 1) % levels.len()],
            None => levels[0],
        }
    }
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ThinkingLevel {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "minimal" | "min" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "extra-high" | "extra_high" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            other => Err(CoreError::Config(format!(
                "invalid thinking level '{other}' (expected off, minimal, low, medium, high, xhigh, or max)"
            ))),
        }
    }
}

/// Wire protocol family used to communicate with a wrapped CLI harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DriverKind {
    /// Agent Client Protocol (JSON-RPC 2.0 over stdio).
    Acp,
    /// Pi coding agent JSONL RPC (`pi --mode rpc`).
    PiRpc,
    /// Anthropic Claude Code bidirectional `stream-json` over stdio.
    ClaudeStreamJson,
    /// `OpenAI` Codex `app-server` JSON-RPC over stdio.
    CodexAppServer,
}

impl DriverKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acp => "acp",
            Self::PiRpc => "pi-rpc",
            Self::ClaudeStreamJson => "claude-stream-json",
            Self::CodexAppServer => "codex-app-server",
        }
    }
}

impl std::fmt::Display for DriverKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One candidate in the opt-in auto routing chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankedProvider {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Resolved target for `/handoff`, `/provider`, CLI `--handoff`/`--provider`, and ACP mode switches.
///
/// Accepts `<provider>`, `<provider>:<model>`, `<provider>/<model>`, `<provider> <model>`,
/// and optional trailing `[effort]` / `<effort>` thinking level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTarget {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ProviderTarget {
    /// Canonical argument string that round-trips cleanly through [`Config::parse_provider_target`].
    #[must_use]
    pub fn canonical_arg(&self) -> String {
        match (self.model.as_deref(), self.effort.as_deref()) {
            (Some(model), Some(effort)) => format!("{}:{model} {effort}", self.provider),
            (Some(model), None) => format!("{}:{model}", self.provider),
            (None, Some(effort)) => format!("{} [{effort}]", self.provider),
            (None, None) => self.provider.clone(),
        }
    }

    /// Human-readable display label matching `Auto selected <provider> (<model>) [<effort>]`.
    #[must_use]
    pub fn display_label(&self) -> String {
        format_provider_target_label(
            &self.provider,
            self.model.as_deref(),
            self.effort.as_deref(),
        )
    }

    /// Parse the optional effort string into a [`ThinkingLevel`].
    pub fn thinking_level(&self) -> Result<Option<ThinkingLevel>> {
        self.effort
            .as_deref()
            .map(str::parse::<ThinkingLevel>)
            .transpose()
    }
}

/// Format a provider + optional model + optional effort label consistently across TUI notices and logs.
#[must_use]
pub fn format_provider_target_label(
    provider: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> String {
    if provider == "auto" {
        return "auto".to_owned();
    }
    let mut out = provider.to_owned();
    if let Some(m) = model.filter(|m| !m.trim().is_empty()) {
        out.push_str(" (");
        out.push_str(m);
        out.push(')');
    }
    if let Some(e) = effort.filter(|e| !e.trim().is_empty()) {
        out.push_str(" [");
        out.push_str(e);
        out.push(']');
    }
    out
}

/// Global defaults section in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultsConfig {
    pub provider: String,
    pub ranking: Vec<RankedProvider>,
    #[serde(alias = "hiddenModels")]
    pub hidden_models: Vec<String>,
    pub model: Option<String>,
    pub approval: ApprovalMode,
    pub store: Option<PathBuf>,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            provider: "pi".to_owned(),
            ranking: Vec::new(),
            hidden_models: Vec::new(),
            model: None,
            approval: ApprovalMode::Ask,
            store: None,
        }
    }
}

/// Per-provider configuration entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub driver: DriverKind,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl ProviderConfig {
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    #[must_use]
    pub fn binary(&self) -> Option<&str> {
        self.command.first().map(String::as_str)
    }
}

/// TUI display settings in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    /// Center the TUI in a bounded column on wide terminals.
    pub zen_mode: bool,
    /// Maximum width in terminal columns when zen mode is enabled.
    pub zen_width: u16,
    /// Theme name: `"auto"` (follow `~/.pi/agent/settings.json`), `"default"`, or a Pi theme name.
    pub theme: String,
    /// Render inline images/screenshots when the terminal supports them (default inherits Pi's `terminal.showImages`, else `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_images: Option<bool>,
    /// Override inline image protocol detection: `"auto"`, `"kitty"`, `"iterm2"`, or `"none"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_protocol: Option<String>,
    /// Preferred inline image width in terminal columns (default inherits Pi's `terminal.imageWidthCells`, else `60`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_width_cells: Option<u16>,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            zen_mode: true,
            zen_width: 100,
            theme: "auto".to_owned(),
            show_images: None,
            image_protocol: None,
            image_width_cells: None,
        }
    }
}

/// Configuration for automatic thread/session titling in `hux` (surfaced to Keel).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutotitleConfig {
    /// Master switch for automatic titling.
    pub enabled: bool,
    /// Accept native title updates emitted by the underlying harness
    /// (e.g. Codex `thread/name/updated`, ACP `session_info_update`, Claude `custom-title`).
    pub from_harness: bool,
    /// Optional provider name to run the small title-generation model on (e.g. `"pi"`, `"agy"`, `"claude"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional small/fast model ID used to generate concise thread titles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional thinking/reasoning effort for the title model (defaults to `"off"` when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Ordered fallback targets tried after the primary `provider`/`model` above when an
    /// attempt fails to start, errors (e.g. `model_not_found`), times out, or returns an empty
    /// title. With no primary set, this list alone is the full ranking.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<AutotitleTarget>,
    /// Optional custom prompt instruction override for title generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Maximum character length of generated / sanitized titles.
    pub max_chars: usize,
    /// Timeout in seconds for background small-model title generation.
    pub timeout_secs: u64,
}

impl Default for AutotitleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            from_harness: true,
            provider: None,
            model: None,
            effort: None,
            fallbacks: Vec::new(),
            prompt: None,
            max_chars: 60,
            timeout_secs: 20,
        }
    }
}

impl AutotitleConfig {
    /// Returns `true` when small-model LLM title generation is enabled and at least one
    /// target (primary or fallback) names a provider or model.
    #[must_use]
    pub fn is_llm_configured(&self) -> bool {
        self.enabled && !self.targets().is_empty()
    }

    /// The primary `provider`/`model`/`effort` as a target, when it names a provider or model.
    #[must_use]
    pub fn primary_target(&self) -> Option<AutotitleTarget> {
        let primary = AutotitleTarget {
            provider: self.provider.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
        }
        .normalized();
        primary.is_usable().then_some(primary)
    }

    /// Ordered, de-duplicated title targets: the primary (if set) followed by `fallbacks`.
    #[must_use]
    pub fn targets(&self) -> Vec<AutotitleTarget> {
        let mut out: Vec<AutotitleTarget> = Vec::new();
        for target in self
            .primary_target()
            .into_iter()
            .chain(
                self.fallbacks
                    .iter()
                    .filter(|t| t.is_usable())
                    .map(AutotitleTarget::normalized),
            )
        {
            if !out.contains(&target) {
                out.push(target);
            }
        }
        out
    }

    /// Effective character cap clamped to a sensible range (`12..=120`).
    #[must_use]
    pub fn effective_max_chars(&self) -> usize {
        self.max_chars.clamp(12, 120)
    }

    /// Effective timeout in seconds (at least 1 second).
    #[must_use]
    pub fn effective_timeout_secs(&self) -> u64 {
        self.timeout_secs.max(1)
    }

    /// Resolved thinking level for the autotitle model (defaults to `ThinkingLevel::Off`).
    pub fn thinking_level(&self) -> Result<ThinkingLevel> {
        match self
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => raw.parse::<ThinkingLevel>(),
            None => Ok(ThinkingLevel::Off),
        }
    }
}

/// One ranked autotitle target: `{ provider, model, effort }` (all optional, at least one of
/// `provider`/`model` required to be usable). Mirrors a `defaults.ranking` entry, except that
/// `provider` may be omitted (or `"auto"`) to inherit the session's active provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutotitleTarget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl AutotitleTarget {
    fn trimmed(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|s| !s.is_empty())
    }

    /// Normalized copy with blank fields collapsed to `None`.
    #[must_use]
    pub fn normalized(&self) -> Self {
        Self {
            provider: Self::trimmed(self.provider.as_deref()).map(str::to_owned),
            model: Self::trimmed(self.model.as_deref()).map(str::to_owned),
            effort: Self::trimmed(self.effort.as_deref()).map(str::to_owned),
        }
    }

    /// `true` when the target names a provider or a model.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        Self::trimmed(self.provider.as_deref()).is_some()
            || Self::trimmed(self.model.as_deref()).is_some()
    }

    /// Resolved thinking level (defaults to `ThinkingLevel::Off`).
    pub fn thinking_level(&self) -> Result<ThinkingLevel> {
        match Self::trimmed(self.effort.as_deref()) {
            Some(raw) => raw.parse::<ThinkingLevel>(),
            None => Ok(ThinkingLevel::Off),
        }
    }
}

/// Default presenter for [`ConversationConfig`]: a small, fast model behind Pi.
pub const DEFAULT_PRESENTER: &str = "pi:ai-router/gpt-6-luna off";

/// Experimental conversational view (off by default). The usual agent does the work; a small
/// tool-less presenter model decides what to say about it. See `docs/conversation-mode.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConversationConfig {
    /// Start TUI sessions in conversation mode.
    pub enabled: bool,
    /// Presenter target, `"provider:model [effort]"`. Independent of the main agent's model.
    /// Must be a Pi or Claude provider: only those can run with tools switched off.
    pub presenter: String,
    /// With nothing written and no tool used, acknowledge the message after this long. Using a
    /// tool gets an acknowledgement at once. Also the earliest an update can come.
    pub ack_after_secs: u64,
    /// Least time between interim messages; the gap grows with every one sent.
    pub update_every_secs: u64,
    /// Most interim messages in one turn (0 turns them off).
    pub max_updates: u32,
    /// Budget for one presenter call, including starting it.
    pub timeout_secs: u64,
}

impl Default for ConversationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            presenter: DEFAULT_PRESENTER.to_owned(),
            ack_after_secs: 6,
            update_every_secs: 30,
            max_updates: 5,
            timeout_secs: 12,
        }
    }
}

/// Execution policy for bridging portable TypeScript Pi extensions onto non-Pi harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TsBridgeMode {
    /// Never spawn the JS/TS extension compatibility bridge.
    Off,
    /// Automatically bridge discovered `.ts`/`.js` extensions classified as portable (excluding disabled).
    #[default]
    Portable,
    /// Only bridge extensions explicitly listed in `enabled_extensions`.
    Allowlist,
}

impl TsBridgeMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Portable => "portable",
            Self::Allowlist => "allowlist",
        }
    }
}

impl std::fmt::Display for TsBridgeMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configuration for Pi extension, skill, prompt template, and theme compatibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PiCompatConfig {
    /// Master switch for Pi resource discovery and compatibility bridging.
    pub enabled: bool,
    /// Auto-discover resources from `~/.pi/agent/` (or `PI_CODING_AGENT_DIR`).
    pub discover_pi_dir: bool,
    /// Optional explicit override for the Pi agent directory (defaults to `~/.pi/agent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_agent_dir: Option<PathBuf>,
    /// Allow loading repo-local `.pi/` resources (prompts, skills, themes, extensions).
    /// Disabled by default for safety, matching Pi's project trust model.
    pub trust_project_pi: bool,
    /// Discover and inject Agent Skills (`SKILL.md`) + `/skill:<name>`.
    pub skills: bool,
    /// Discover and expand Pi Markdown prompt templates (`prompts/*.md`).
    pub prompts: bool,
    /// Discover and load Pi JSON themes (`themes/*.json`) in `hux-tui`.
    pub themes: bool,
    /// Bridging mode for portable TypeScript/JavaScript Pi extensions on non-Pi harnesses.
    pub ts_bridge: TsBridgeMode,
    /// Expose `pi.registerTool(...)` tools via a local MCP bridge on non-Pi harnesses.
    pub mcp_tool_bridge: bool,
    /// Additional Pi package directories to discover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_packages: Vec<PathBuf>,
    /// Additional skill directories or `SKILL.md` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_skills: Vec<PathBuf>,
    /// Additional prompt template directories or `.md` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_prompts: Vec<PathBuf>,
    /// Additional theme directories or `.json` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_themes: Vec<PathBuf>,
    /// Additional extension files or directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_extensions: Vec<PathBuf>,
    /// Explicit extension allowlist (names or file stems) used in `allowlist` mode or to force-enable `partial` extensions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_extensions: Vec<String>,
    /// Extension names or file stems to skip in the non-Pi bridge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_extensions: Vec<String>,
}

impl Default for PiCompatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            discover_pi_dir: true,
            pi_agent_dir: None,
            trust_project_pi: false,
            skills: true,
            prompts: true,
            themes: true,
            ts_bridge: TsBridgeMode::Portable,
            mcp_tool_bridge: true,
            extra_packages: Vec::new(),
            extra_skills: Vec::new(),
            extra_prompts: Vec::new(),
            extra_themes: Vec::new(),
            extra_extensions: Vec::new(),
            enabled_extensions: Vec::new(),
            disabled_extensions: vec!["herdr-agent-state".to_owned()],
        }
    }
}

/// Top-level `hux` TOML configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub defaults: DefaultsConfig,
    pub tui: TuiConfig,
    pub autotitle: AutotitleConfig,
    pub conversation: ConversationConfig,
    pub pi_compat: PiCompatConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Shared native instructions; agents-md reads this only from user config.
    pub instructions: Option<PathBuf>,
    pub instruction_destinations: BTreeMap<String, PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        let mut providers = BTreeMap::new();
        providers.insert(
            "agy".to_owned(),
            ProviderConfig {
                driver: DriverKind::Acp,
                command: vec!["agy".to_owned(), "acp".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Antigravity CLI via ACP".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "gemini".to_owned(),
            ProviderConfig {
                driver: DriverKind::Acp,
                command: vec!["gemini".to_owned(), "--acp".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Google Gemini CLI via ACP".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "grok".to_owned(),
            ProviderConfig {
                driver: DriverKind::Acp,
                command: vec!["grok".to_owned(), "agent".to_owned(), "stdio".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Grok Build via ACP".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "opencode".to_owned(),
            ProviderConfig {
                driver: DriverKind::Acp,
                command: vec!["opencode".to_owned(), "acp".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("OpenCode CLI via ACP".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "pi".to_owned(),
            ProviderConfig {
                driver: DriverKind::PiRpc,
                command: vec!["pi".to_owned(), "--mode".to_owned(), "rpc".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Pi Coding Agent via JSONL RPC".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "claude".to_owned(),
            ProviderConfig {
                driver: DriverKind::ClaudeStreamJson,
                command: vec!["claude".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Anthropic Claude Code via stream-json".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "codex".to_owned(),
            ProviderConfig {
                driver: DriverKind::CodexAppServer,
                command: vec!["codex".to_owned(), "app-server".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("OpenAI Codex CLI via app-server JSON-RPC".to_owned()),
                enabled: Some(true),
            },
        );

        Self {
            defaults: DefaultsConfig::default(),
            tui: TuiConfig::default(),
            autotitle: AutotitleConfig::default(),
            conversation: ConversationConfig::default(),
            pi_compat: PiCompatConfig::default(),
            providers,
            instructions: None,
            instruction_destinations: BTreeMap::new(),
        }
    }
}

/// Partial overlay struct used when merging user/project TOML or Lua files onto defaults.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct PartialConfig {
    pub(crate) instructions: Option<PathBuf>,
    pub(crate) instruction_destinations: Option<BTreeMap<String, PathBuf>>,
    pub(crate) defaults: Option<PartialDefaults>,
    pub(crate) tui: Option<PartialTuiConfig>,
    pub(crate) autotitle: Option<PartialAutotitleConfig>,
    pub(crate) conversation: Option<PartialConversationConfig>,
    pub(crate) pi_compat: Option<PartialPiCompatConfig>,
    pub(crate) providers: Option<BTreeMap<String, PartialProviderConfig>>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PartialAutotitleConfig {
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
    #[serde(default)]
    pub(crate) from_harness: Option<bool>,
    #[serde(default)]
    pub(crate) provider: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) effort: Option<String>,
    #[serde(default, deserialize_with = "deserialize_autotitle_fallbacks")]
    pub(crate) fallbacks: Option<Vec<PartialAutotitleTarget>>,
    #[serde(default)]
    pub(crate) prompt: Option<String>,
    #[serde(default)]
    pub(crate) max_chars: Option<usize>,
    #[serde(default)]
    pub(crate) timeout_secs: Option<u64>,
    /// Shorthand string such as `"pi:ai-router/claude-haiku-5-5"` parsed via `Config::parse_provider_target`.
    #[serde(skip)]
    pub(crate) target: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PartialConversationConfig {
    pub(crate) enabled: Option<bool>,
    pub(crate) presenter: Option<String>,
    pub(crate) ack_after_secs: Option<u64>,
    pub(crate) update_every_secs: Option<u64>,
    pub(crate) max_updates: Option<u32>,
    pub(crate) timeout_secs: Option<u64>,
}

/// A ranked autotitle fallback entry: a `{ provider, model, effort }` table or a
/// `"provider:model [effort]"` shorthand string.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum PartialAutotitleTarget {
    Shorthand(String),
    Table(AutotitleTarget),
}

/// Accept a list of fallback targets, or an empty Lua table (`{}`), which serializes as a map.
fn deserialize_autotitle_fallbacks<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<PartialAutotitleTarget>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    #[allow(clippy::zero_sized_map_values)]
    enum Raw {
        List(Vec<PartialAutotitleTarget>),
        Empty(BTreeMap<String, serde::de::IgnoredAny>),
    }
    match Raw::deserialize(deserializer)? {
        Raw::List(list) => Ok(Some(list)),
        Raw::Empty(map) if map.is_empty() => Ok(Some(Vec::new())),
        Raw::Empty(_) => Err(serde::de::Error::custom(
            "autotitle.fallbacks expects a list of { provider, model, effort } tables or \"provider:model\" strings",
        )),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PartialProviderConfig {
    #[serde(default)]
    pub(crate) driver: Option<DriverKind>,
    #[serde(default)]
    pub(crate) command: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PartialTuiConfig {
    pub(crate) zen_mode: Option<bool>,
    pub(crate) zen_width: Option<u16>,
    pub(crate) show_images: Option<bool>,
    pub(crate) image_protocol: Option<String>,
    pub(crate) image_width_cells: Option<u16>,
    pub(crate) theme: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PartialPiCompatConfig {
    pub(crate) enabled: Option<bool>,
    pub(crate) discover_pi_dir: Option<bool>,
    pub(crate) pi_agent_dir: Option<PathBuf>,
    pub(crate) trust_project_pi: Option<bool>,
    pub(crate) skills: Option<bool>,
    pub(crate) prompts: Option<bool>,
    pub(crate) themes: Option<bool>,
    pub(crate) ts_bridge: Option<TsBridgeMode>,
    pub(crate) mcp_tool_bridge: Option<bool>,
    pub(crate) extra_packages: Option<Vec<PathBuf>>,
    pub(crate) extra_skills: Option<Vec<PathBuf>>,
    pub(crate) extra_prompts: Option<Vec<PathBuf>>,
    pub(crate) extra_themes: Option<Vec<PathBuf>>,
    pub(crate) extra_extensions: Option<Vec<PathBuf>>,
    pub(crate) enabled_extensions: Option<Vec<String>>,
    pub(crate) disabled_extensions: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PartialDefaults {
    pub(crate) provider: Option<String>,
    pub(crate) ranking: Option<Vec<RankedProvider>>,
    #[serde(alias = "hiddenModels")]
    pub(crate) hidden_models: Option<Vec<String>>,
    pub(crate) model: Option<String>,
    pub(crate) approval: Option<ApprovalMode>,
    pub(crate) store: Option<PathBuf>,
}

impl Config {
    /// Hux Lua config path: `$HUX_LUA_CONFIG`, `$XDG_CONFIG_HOME/hux/init.lua`,
    /// or `~/.config/hux/init.lua`.
    #[must_use]
    pub fn default_lua_config_path() -> PathBuf {
        if let Some(p) = std::env::var_os("HUX_LUA_CONFIG")
            && !p.is_empty()
        {
            return PathBuf::from(p);
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("hux")
            .join("init.lua")
    }

    /// Legacy TOML config path: `$XDG_CONFIG_HOME/hux/config.toml` or `~/.config/hux/config.toml`.
    #[must_use]
    pub fn default_config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("hux")
            .join("config.toml")
    }

    /// Standard XDG data path for SQLite sessions.
    #[must_use]
    pub fn default_store_path() -> PathBuf {
        let data = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
        let db = data.join("hux/sessions.db");
        let legacy = data.join("loomd/sessions.db");
        if !db.exists() && legacy.is_file() { legacy } else { db }
    }

    /// Standard XDG data path for TUI tracing logs.
    #[must_use]
    pub fn default_log_path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("hux")
            .join("hux.log")
    }

    /// Resolve effective SQLite database path (expanding leading `~/`).
    #[must_use]
    pub fn store_path(&self) -> PathBuf {
        match &self.defaults.store {
            Some(p) => expand_tilde(p),
            None => Self::default_store_path(),
        }
    }

    /// Include migration sources: creating a new global file would mask them.
    #[must_use]
    pub fn has_global_config() -> bool {
        Self::default_config_path().exists() || Self::default_lua_config_path().exists()
            || Self::prior_config_paths().iter().any(|p| p.is_file())
    }

    fn prior_config_paths() -> [PathBuf; 2] {
        let root = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        [root.join("loomd/config.toml"), root.join("keel/init.lua")]
    }

    /// Load configuration layering:
    /// 1. Built-in defaults
    /// 2. Explicit `--config` (`*.lua` or TOML), OR legacy `~/.config/hux/config.toml`
    ///    followed by unified `~/.config/hux/init.lua` (`$HUX_LUA_CONFIG`)
    /// 3. Project overrides in `cwd`: `.hux.toml`, then `.hux.lua`, then `.keel.lua`.
    pub fn load(explicit_path: Option<&Path>, cwd: Option<&Path>) -> Result<Self> {
        let mut config = Self::default();

        if let Some(path) = explicit_path {
            config.merge_any_file(path)?;
        } else {
            let legacy_toml = Self::default_config_path();
            let lua = Self::default_lua_config_path();
            if !legacy_toml.exists() && !lua.exists() {
                for prior in Self::prior_config_paths() {
                    if prior.is_file() { config.merge_any_file(&prior)?; }
                }
            }
            if legacy_toml.exists() {
                config.merge_file(&legacy_toml)?;
            }
            if lua.exists() {
                config.merge_lua_file(&lua)?;
            }
        }

        if let Some(dir) = cwd {
            for name in [".hux.toml", ".hux.lua", ".keel.lua"] {
                let project_path = dir.join(name);
                if project_path.exists() {
                    config.merge_any_file(&project_path)?;
                }
            }
        }

        config.validate()?;
        Ok(config)
    }

    fn merge_any_file(&mut self, path: &Path) -> Result<()> {
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lua"))
        {
            self.merge_lua_file(path)
        } else {
            self.merge_file(path)
        }
    }

    fn merge_lua_file(&mut self, path: &Path) -> Result<()> {
        let raw = std::fs::read_to_string(path).map_err(|source| CoreError::ConfigRead {
            path: path.to_path_buf(),
            source,
        })?;
        self.merge_lua_str(&raw, path)
    }

    /// Merge Lua configuration source onto `self` without running final `validate()`.
    pub fn merge_lua_str(&mut self, raw: &str, path: &Path) -> Result<()> {
        let partials = crate::lua_config::eval_lua_config(raw, path)?;
        for partial in partials {
            self.apply_partial(partial)?;
        }
        Ok(())
    }

    fn merge_file(&mut self, path: &Path) -> Result<()> {
        let raw = std::fs::read_to_string(path).map_err(|source| CoreError::ConfigRead {
            path: path.to_path_buf(),
            source,
        })?;
        let partial: PartialConfig =
            toml::from_str(&raw).map_err(|source| CoreError::ConfigParse {
                path: path.to_path_buf(),
                source,
            })?;
        self.apply_partial(partial)
    }

    fn apply_partial(&mut self, partial: PartialConfig) -> Result<()> {
        if partial.instructions.is_some() {
            self.instructions = partial.instructions;
        }
        if let Some(destinations) = partial.instruction_destinations {
            self.instruction_destinations = destinations;
        }
        if let Some(defaults) = partial.defaults {
            if let Some(provider) = defaults.provider {
                self.defaults.provider = provider;
            }
            if let Some(hidden) = defaults.hidden_models {
                self.defaults.hidden_models = hidden;
            }
            if let Some(ranking) = defaults.ranking {
                self.defaults.ranking = ranking;
            }
            if defaults.model.is_some() {
                self.defaults.model = defaults.model;
            }
            if let Some(approval) = defaults.approval {
                self.defaults.approval = approval;
            }
            if defaults.store.is_some() {
                self.defaults.store = defaults.store;
            }
        }

        if let Some(tui) = partial.tui {
            if let Some(enabled) = tui.zen_mode {
                self.tui.zen_mode = enabled;
            }
            if let Some(width) = tui.zen_width {
                self.tui.zen_width = width;
            }
            if let Some(theme) = tui.theme {
                self.tui.theme = theme;
            }
            if tui.show_images.is_some() {
                self.tui.show_images = tui.show_images;
            }
            if tui.image_protocol.is_some() {
                self.tui.image_protocol = tui.image_protocol;
            }
            if tui.image_width_cells.is_some() {
                self.tui.image_width_cells = tui.image_width_cells;
            }
        }

        if let Some(pi) = partial.pi_compat {
            if let Some(enabled) = pi.enabled {
                self.pi_compat.enabled = enabled;
            }
            if let Some(discover) = pi.discover_pi_dir {
                self.pi_compat.discover_pi_dir = discover;
            }
            if pi.pi_agent_dir.is_some() {
                self.pi_compat.pi_agent_dir = pi.pi_agent_dir;
            }
            if let Some(trust) = pi.trust_project_pi {
                self.pi_compat.trust_project_pi = trust;
            }
            if let Some(skills) = pi.skills {
                self.pi_compat.skills = skills;
            }
            if let Some(prompts) = pi.prompts {
                self.pi_compat.prompts = prompts;
            }
            if let Some(themes) = pi.themes {
                self.pi_compat.themes = themes;
            }
            if let Some(ts_bridge) = pi.ts_bridge {
                self.pi_compat.ts_bridge = ts_bridge;
            }
            if let Some(mcp_tool_bridge) = pi.mcp_tool_bridge {
                self.pi_compat.mcp_tool_bridge = mcp_tool_bridge;
            }
            if let Some(extra) = pi.extra_packages {
                self.pi_compat.extra_packages = extra;
            }
            if let Some(extra) = pi.extra_skills {
                self.pi_compat.extra_skills = extra;
            }
            if let Some(extra) = pi.extra_prompts {
                self.pi_compat.extra_prompts = extra;
            }
            if let Some(extra) = pi.extra_themes {
                self.pi_compat.extra_themes = extra;
            }
            if let Some(extra) = pi.extra_extensions {
                self.pi_compat.extra_extensions = extra;
            }
            if let Some(enabled) = pi.enabled_extensions {
                self.pi_compat.enabled_extensions = enabled;
            }
            if let Some(disabled) = pi.disabled_extensions {
                self.pi_compat.disabled_extensions = disabled;
            }
        }

        if let Some(providers) = partial.providers {
            for (name, patch) in providers {
                if let Some(existing) = self.providers.get_mut(&name) {
                    if let Some(driver) = patch.driver {
                        existing.driver = driver;
                    }
                    if let Some(command) = patch.command {
                        existing.command = command;
                    }
                    if let Some(env) = patch.env {
                        existing.env = env;
                    }
                    if patch.model.is_some() {
                        existing.model = patch.model;
                    }
                    if patch.description.is_some() {
                        existing.description = patch.description;
                    }
                    if patch.enabled.is_some() {
                        existing.enabled = patch.enabled;
                    }
                } else {
                    let driver = patch.driver.ok_or_else(|| {
                        CoreError::Config(format!(
                            "provider '{name}' is not built-in and requires a 'driver' field"
                        ))
                    })?;
                    let command = patch.command.ok_or_else(|| {
                        CoreError::Config(format!(
                            "provider '{name}' is not built-in and requires a 'command' field"
                        ))
                    })?;
                    self.providers.insert(
                        name,
                        ProviderConfig {
                            driver,
                            command,
                            env: patch.env.unwrap_or_default(),
                            model: patch.model,
                            description: patch.description,
                            enabled: patch.enabled,
                        },
                    );
                }
            }
        }

        if let Some(at) = partial.autotitle {
            if let Some(enabled) = at.enabled {
                self.autotitle.enabled = enabled;
            }
            if let Some(from_harness) = at.from_harness {
                self.autotitle.from_harness = from_harness;
            }
            if let Some(target_raw) = at.target {
                let parsed = self.parse_provider_target(&target_raw)?;
                self.autotitle.provider = Some(parsed.provider);
                self.autotitle.model = parsed.model;
                if parsed.effort.is_some() {
                    self.autotitle.effort = parsed.effort;
                }
            }
            if let Some(provider) = at.provider {
                let trimmed = provider.trim();
                self.autotitle.provider = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
            }
            if let Some(model) = at.model {
                let trimmed = model.trim();
                self.autotitle.model = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
            }
            if let Some(effort) = at.effort {
                let trimmed = effort.trim();
                self.autotitle.effort = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
            }
            if let Some(fallbacks) = at.fallbacks {
                self.autotitle.fallbacks = fallbacks
                    .into_iter()
                    .map(|entry| match entry {
                        PartialAutotitleTarget::Table(t) => Ok(t.normalized()),
                        PartialAutotitleTarget::Shorthand(raw) => {
                            let parsed = self.parse_provider_target(&raw)?;
                            Ok(AutotitleTarget {
                                provider: Some(parsed.provider),
                                model: parsed.model,
                                effort: parsed.effort,
                            })
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
            }
            if let Some(prompt) = at.prompt {
                let trimmed = prompt.trim();
                self.autotitle.prompt = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
            }
            if let Some(max_chars) = at.max_chars {
                self.autotitle.max_chars = max_chars;
            }
            if let Some(timeout_secs) = at.timeout_secs {
                self.autotitle.timeout_secs = timeout_secs;
            }
        }

        if let Some(c) = partial.conversation {
            let conv = &mut self.conversation;
            conv.enabled = c.enabled.unwrap_or(conv.enabled);
            if let Some(presenter) = c.presenter {
                presenter.trim().clone_into(&mut conv.presenter);
            }
            conv.ack_after_secs = c.ack_after_secs.unwrap_or(conv.ack_after_secs);
            conv.update_every_secs = c.update_every_secs.unwrap_or(conv.update_every_secs);
            conv.max_updates = c.max_updates.unwrap_or(conv.max_updates);
            conv.timeout_secs = c.timeout_secs.unwrap_or(conv.timeout_secs);
        }

        Ok(())
    }

    /// Validate that all enabled providers have non-empty commands and default provider exists.
    pub fn validate(&self) -> Result<()> {
        for (name, provider) in &self.providers {
            if provider.is_enabled() && provider.command.is_empty() {
                return Err(CoreError::Config(format!(
                    "provider '{name}' has an empty command array"
                )));
            }
        }
        if self.providers.contains_key("auto") {
            return Err(CoreError::Config("provider name 'auto' is reserved".into()));
        }
        let mut candidates = std::collections::HashSet::new();
        for entry in &self.defaults.ranking {
            let cfg = self.provider(&entry.provider)?;
            if let Some(level) = entry.effort.as_deref()
                && (!matches!(cfg.driver, DriverKind::PiRpc | DriverKind::Acp)
                    || !matches!(
                        level,
                        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                    ))
            {
                return Err(CoreError::Config(format!(
                    "unsupported ranked effort {level:?} for {}",
                    entry.provider
                )));
            }
            if entry.model.as_ref().is_some_and(|m| m.trim().is_empty())
                || !candidates.insert((
                    &entry.provider,
                    entry.model.as_ref().or(cfg.model.as_ref()),
                    entry.effort.as_ref(),
                ))
            {
                return Err(CoreError::Config(format!(
                    "invalid or duplicate defaults.ranking entry: {entry:?}"
                )));
            }
        }
        if self.defaults.provider == "auto" {
            if self.defaults.ranking.is_empty() {
                return Err(CoreError::Config(
                    "auto requires a nonempty defaults.ranking".into(),
                ));
            }
        } else if !self.providers.contains_key(&self.defaults.provider) {
            return Err(CoreError::Config(format!(
                "default provider '{}' is not defined in [providers]",
                self.defaults.provider
            )));
        }
        if self.autotitle.enabled {
            for target in self.autotitle.targets() {
                if let Some(ref provider) = target.provider
                    && provider != "auto"
                {
                    let _ = self.provider(provider)?;
                }
                let _ = target.thinking_level()?;
            }
            let _ = self.autotitle.thinking_level()?;
        }
        if self.conversation.enabled {
            self.presenter_target(&self.conversation.presenter)?;
        }
        Ok(())
    }

    /// Parse a conversation presenter target. Only providers that can be started without any
    /// tools are accepted, so the presenter can never act.
    pub fn presenter_target(&self, raw: &str) -> Result<ProviderTarget> {
        let target = self.parse_provider_target(raw)?;
        target.thinking_level()?;
        let toolless = self.provider(&target.provider).is_ok_and(|p| {
            matches!(p.driver, DriverKind::PiRpc | DriverKind::ClaudeStreamJson)
        });
        if !toolless {
            return Err(CoreError::Config(format!(
                "conversation presenter '{raw}' needs a Pi or Claude provider (the ones that can run without tools)"
            )));
        }
        Ok(target)
    }

    pub fn provider(&self, name: &str) -> Result<&ProviderConfig> {
        self.providers
            .get(name)
            .filter(|p| p.is_enabled())
            .ok_or_else(|| CoreError::UnknownProvider(name.to_owned()))
    }

    /// Parse a provider or provider+model(+effort) target specification.
    ///
    /// Supported forms:
    /// - `<provider>` or `auto`
    /// - `<provider>:<model>` (e.g. `pi:ai-router/claude-opus-5-5`, `codex:gpt-5.4`)
    /// - `<provider>/<model>` when `<provider>` is an enabled configured provider
    /// - `<provider> <model>` or `<provider> (<model>)`
    /// - Optional trailing `<effort>` or `[<effort>]` thinking level (e.g. `medium`, `[high]`)
    pub fn parse_provider_target(&self, raw: &str) -> Result<ProviderTarget> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Config("empty provider target".to_owned()));
        }

        if trimmed == "auto" {
            return Ok(ProviderTarget {
                provider: "auto".to_owned(),
                model: None,
                effort: None,
            });
        }
        if self.provider(trimmed).is_ok() {
            return Ok(ProviderTarget {
                provider: trimmed.to_owned(),
                model: None,
                effort: None,
            });
        }

        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        match tokens.as_slice() {
            [single] => self.parse_inline_provider_model(single),
            [first, second] => {
                if let Some((provider, model)) = self.try_split_inline_combo(first)? {
                    let level = parse_effort_token(second)?;
                    return Ok(ProviderTarget {
                        provider,
                        model: Some(model),
                        effort: Some(level.as_str().to_owned()),
                    });
                }
                if *first == "auto" {
                    return Err(CoreError::Config(
                        "provider 'auto' follows defaults.ranking and does not accept model or effort overrides".to_owned(),
                    ));
                }
                self.provider(first)?;
                if second.starts_with('[') && second.ends_with(']') {
                    let level = parse_effort_token(second)?;
                    return Ok(ProviderTarget {
                        provider: (*first).to_owned(),
                        model: None,
                        effort: Some(level.as_str().to_owned()),
                    });
                }
                let model = strip_wrapping_parens(second);
                if model.is_empty() {
                    return Err(CoreError::Config(format!(
                        "missing model for provider '{first}'"
                    )));
                }
                Ok(ProviderTarget {
                    provider: (*first).to_owned(),
                    model: Some(model.to_owned()),
                    effort: None,
                })
            }
            [first, second, third] => {
                if *first == "auto" {
                    return Err(CoreError::Config(
                        "provider 'auto' follows defaults.ranking and does not accept model or effort overrides".to_owned(),
                    ));
                }
                self.provider(first)?;
                let model = strip_wrapping_parens(second);
                if model.is_empty() {
                    return Err(CoreError::Config(format!(
                        "missing model for provider '{first}'"
                    )));
                }
                let level = parse_effort_token(third)?;
                Ok(ProviderTarget {
                    provider: (*first).to_owned(),
                    model: Some(model.to_owned()),
                    effort: Some(level.as_str().to_owned()),
                })
            }
            _ => Err(CoreError::Config(format!(
                "invalid provider/model target '{trimmed}' (expected <provider>, <provider>:<model>, or <provider> <model> [effort])"
            ))),
        }
    }

    fn parse_inline_provider_model(&self, token: &str) -> Result<ProviderTarget> {
        if let Some((provider, model)) = self.try_split_inline_combo(token)? {
            return Ok(ProviderTarget {
                provider,
                model: Some(model),
                effort: None,
            });
        }
        Err(CoreError::UnknownProvider(token.to_owned()))
    }

    fn try_split_inline_combo(&self, token: &str) -> Result<Option<(String, String)>> {
        if let Some((left, right)) = token.split_once(':') {
            if left == "auto" {
                return Err(CoreError::Config(
                    "provider 'auto' follows defaults.ranking and does not accept a model override"
                        .to_owned(),
                ));
            }
            self.provider(left)?;
            let model = strip_wrapping_parens(right.trim());
            if model.is_empty() {
                return Err(CoreError::Config(format!("missing model after '{left}:'")));
            }
            return Ok(Some((left.to_owned(), model.to_owned())));
        }
        if let Some((left, right)) = token.split_once('/') {
            if left == "auto" {
                return Err(CoreError::Config(
                    "provider 'auto' follows defaults.ranking and does not accept a model override"
                        .to_owned(),
                ));
            }
            if self.provider(left).is_ok() {
                let model = strip_wrapping_parens(right.trim());
                if model.is_empty() {
                    return Err(CoreError::Config(format!("missing model after '{left}/'")));
                }
                return Ok(Some((left.to_owned(), model.to_owned())));
            }
        }
        Ok(None)
    }

    /// Render a clean, commented default TOML file suitable for `hux init --toml`.
    #[must_use]
    pub fn render_default_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    /// Render a default Lua configuration block suitable for `~/.config/hux/init.lua`.
    #[must_use]
    pub fn render_default_lua(&self) -> String {
        format!(
            r#"-- Keel + Hux agent configuration (~/.config/hux/init.lua)
-- Project-local overrides can live in .keel.lua, .hux.lua, or .hux.toml.

hux.agent({{
  provider = {provider:?}, -- set to "auto" to use ranking below
  approval = {approval:?}, -- "ask" | "auto-edit" | "yolo" | "plan"
  -- Auto-title threads using a fast/small model (native harness titles like Codex/ACP
  -- always propagate when enabled; shorthand: autotitle = "pi:ai-router/claude-haiku-5-5").
  -- autotitle = {{
  --   enabled = true,
  --   from_harness = true,
  --   provider = "pi",
  --   model = "ai-router/claude-haiku-5-5",
  --   effort = "off",
  --   -- Tried in order when the model above fails to start, errors (e.g. model_not_found),
  --   -- times out, or returns no usable title. timeout_secs is shared across all attempts.
  --   -- Entries are {{ provider, model, effort }} tables or "provider:model effort" strings;
  --   -- omit provider/model above to make this list the whole ranking.
  --   fallbacks = {{
  --     {{ provider = "pi", model = "ai-router/claude-sonnet-5-5", effort = "off" }},
  --   }},
  -- }},
  -- ranking = {{
  --   {{ provider = "pi",  model = "ai-router/claude-opus-5-5", effort = "medium" }},
  --   {{ provider = "agy", model = "gemini-4-neon",             effort = "medium" }},
  -- }},
  tui = {{
    theme = {theme:?},
    zen_mode = {zen_mode}, -- center the transcript on wide terminals
    zen_width = {zen_width},
    -- show_images = true, -- defaults to Pi's terminal settings
    -- image_protocol = "auto", -- auto | kitty | iterm2 | none
    -- image_width_cells = 60,
  }},
  -- Built in: agy, claude, codex, gemini, grok, opencode, pi. See: hux providers
  -- Only overrides and extra names go here; see examples/accounts.lua.
  -- providers = {{
  --   opencode = {{
  --     driver = "acp",
  --     command = {{ "opencode", "acp" }},
  --     model = "opencode-go/gpt-6-luna",
  --   }},
  -- }},
}})
"#,
            provider = self.defaults.provider,
            approval = self.defaults.approval.as_str(),
            theme = self.tui.theme,
            zen_mode = self.tui.zen_mode,
            zen_width = self.tui.zen_width,
        )
    }
}

fn strip_wrapping_parens(raw: &str) -> &str {
    raw.strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(raw)
        .trim()
}

fn parse_effort_token(raw: &str) -> Result<ThinkingLevel> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw)
        .trim();
    inner.parse::<ThinkingLevel>()
}

#[must_use]
pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(stripped) = path.strip_prefix("~")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(stripped);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid_and_has_all_builtin_providers() {
        let cfg = Config::default();
        cfg.validate().expect("default config should validate");
        assert_eq!(ApprovalMode::default(), ApprovalMode::Ask);
        assert_eq!(cfg.defaults.approval, ApprovalMode::Ask);
        assert!(cfg.tui.zen_mode);
        assert_eq!(cfg.tui.zen_width, 100);
        for name in ["agy", "gemini", "grok", "opencode", "pi", "claude", "codex"] {
            assert!(cfg.provider(name).is_ok(), "missing provider {name}");
        }
    }

    #[test]
    fn auto_requires_distinct_enabled_candidates_and_project_ranking_replaces_user_list() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let user = dir.join("user.toml");
        let project = dir.join(".hux.toml");
        std::fs::write(
            &user,
            "[defaults]\nprovider='auto'\nranking=[{provider='agy'}]",
        )
        .unwrap();
        std::fs::write(
            &project,
            "[defaults]\nranking=[{provider='pi',model='one'},{provider='pi',model='two'}]",
        )
        .unwrap();
        let mut cfg = Config::load(Some(&user), Some(&dir)).unwrap();
        assert_eq!(cfg.defaults.ranking.len(), 2);
        assert_eq!(cfg.defaults.ranking[0].model.as_deref(), Some("one"));
        cfg.defaults.ranking[1].model = Some("one".into());
        assert!(cfg.validate().is_err());
        cfg.defaults.ranking.pop();
        cfg.providers.get_mut("pi").unwrap().enabled = Some(false);
        assert!(cfg.validate().is_err());
        cfg.defaults.ranking.clear();
        assert!(cfg.validate().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn approval_mode_parsing() {
        assert_eq!("ask".parse::<ApprovalMode>().unwrap(), ApprovalMode::Ask);
        assert_eq!(
            "auto-edit".parse::<ApprovalMode>().unwrap(),
            ApprovalMode::AutoEdit
        );
        assert_eq!("yolo".parse::<ApprovalMode>().unwrap(), ApprovalMode::Yolo);
        assert_eq!("plan".parse::<ApprovalMode>().unwrap(), ApprovalMode::Plan);
        assert!("nonsense".parse::<ApprovalMode>().is_err());
    }

    #[test]
    fn toml_roundtrip_and_overlay_merge() {
        let dir = std::env::temp_dir().join(format!("hux-cfg-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"
[defaults]
provider = "codex"
approval = "auto-edit"

[tui]
zen_mode = false
zen_width = 88

[providers.custom]
driver = "acp"
command = ["my-agent", "--acp"]
"#,
        )
        .unwrap();

        let loaded = Config::load(Some(&cfg_path), None).unwrap();
        assert_eq!(loaded.defaults.provider, "codex");
        assert_eq!(loaded.defaults.approval, ApprovalMode::AutoEdit);
        assert!(!loaded.tui.zen_mode);
        assert_eq!(loaded.tui.zen_width, 88);
        assert!(loaded.provider("custom").is_ok());
        assert!(loaded.provider("claude").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_provider_target_supports_combos_and_effort() {
        let mut cfg = Config::default();

        // Bare providers and auto
        assert_eq!(
            cfg.parse_provider_target("codex").unwrap(),
            ProviderTarget {
                provider: "codex".to_owned(),
                model: None,
                effort: None,
            }
        );
        assert_eq!(
            cfg.parse_provider_target("auto").unwrap(),
            ProviderTarget {
                provider: "auto".to_owned(),
                model: None,
                effort: None,
            }
        );

        // Colon, slash, and whitespace combos
        for input in [
            "codex:gpt-5.4",
            "codex/gpt-5.4",
            "codex gpt-5.4",
            "codex (gpt-5.4)",
        ] {
            let parsed = cfg.parse_provider_target(input).unwrap();
            assert_eq!(
                parsed,
                ProviderTarget {
                    provider: "codex".to_owned(),
                    model: Some("gpt-5.4".to_owned()),
                    effort: None,
                },
                "input: {input}"
            );
            assert_eq!(
                cfg.parse_provider_target(&parsed.canonical_arg()).unwrap(),
                parsed
            );
            assert_eq!(parsed.display_label(), "codex (gpt-5.4)");
        }

        // Nested slash in model ID + effort variants
        for input in [
            "pi:ai-router/claude-opus-5-5 medium",
            "pi:ai-router/claude-opus-5-5 [medium]",
            "pi/ai-router/claude-opus-5-5 medium",
            "pi ai-router/claude-opus-5-5 medium",
            "pi (ai-router/claude-opus-5-5) [medium]",
        ] {
            let parsed = cfg.parse_provider_target(input).unwrap();
            assert_eq!(
                parsed,
                ProviderTarget {
                    provider: "pi".to_owned(),
                    model: Some("ai-router/claude-opus-5-5".to_owned()),
                    effort: Some("medium".to_owned()),
                },
                "input: {input}"
            );
            assert_eq!(parsed.thinking_level().unwrap(), Some(ThinkingLevel::Medium));
            assert_eq!(
                cfg.parse_provider_target(&parsed.canonical_arg()).unwrap(),
                parsed
            );
            assert_eq!(
                parsed.display_label(),
                "pi (ai-router/claude-opus-5-5) [medium]"
            );
        }

        // Model ID containing a colon (e.g. Ollama tag)
        assert_eq!(
            cfg.parse_provider_target("opencode:ollama/llama3:8b").unwrap(),
            ProviderTarget {
                provider: "opencode".to_owned(),
                model: Some("ollama/llama3:8b".to_owned()),
                effort: None,
            }
        );

        // Provider with bracketed effort only
        let effort_only = cfg.parse_provider_target("pi [high]").unwrap();
        assert_eq!(
            effort_only,
            ProviderTarget {
                provider: "pi".to_owned(),
                model: None,
                effort: Some("high".to_owned()),
            }
        );
        assert_eq!(
            cfg.parse_provider_target(&effort_only.canonical_arg())
                .unwrap(),
            effort_only
        );

        // Rejection cases
        assert!(cfg.parse_provider_target("").is_err());
        assert!(cfg.parse_provider_target("auto:gpt-5.4").is_err());
        assert!(cfg.parse_provider_target("auto gpt-5.4").is_err());
        assert!(cfg.parse_provider_target("unknown:gpt-5.4").is_err());
        assert!(cfg.parse_provider_target("ai-router/claude-opus-5-5").is_err());
        assert!(cfg.parse_provider_target("codex:").is_err());
        assert!(cfg.parse_provider_target("codex gpt-5.4 bogus").is_err());

        // Disabled provider rejected
        cfg.providers.get_mut("codex").unwrap().enabled = Some(false);
        assert!(cfg.parse_provider_target("codex:gpt-5.4").is_err());
    }

    #[test]
    fn lua_config_coexists_with_keel_init_and_merges_settings() {
        let lua_src = r#"
local leader = "ctrl+f"
rex.bind(leader .. ">|", "pane.split.right")
rex.bind(leader .. ">-", "pane.split.down")
rex.mode("resize", { exclusive = true })
rex.unbind("ctrl+shift+t")
rex.set("theme", "Gruber Darker")
rex.set("font.size", 14)
rex.host({ label = "studio", endpoint = "ssh://studio" })
rex.action({
  name = "custom",
  title = "Custom",
  run = function(ctx, args)
    rex.client.queue("pane.zoom")
  end,
})
assert(rex.json.decode(rex.json.encode({ ok = true })).ok == true)
assert(rex.match.uuid({ prefix = "T-" }).matcher == "uuid")

keel.agent({
  provider = "auto",
  hiddenModels = { "pi:router/test" },
  approval = "yolo",
  ranking = {
    { provider = "pi",  model = "ai-router/claude-opus-5-5", effort = "medium" },
    { provider = "agy", model = "gemini-4-neon",             effort = "medium" },
    { provider = "pi",  model = "ai-router/gpt-6.2-sol",     effort = "high" },
  },
  tui = { theme = "tokyonight", zen_mode = false, show_images = true, image_protocol = "kitty" },
  pi_compat = { trust_project_pi = true, ts_bridge = "allowlist" },
  providers = {
    opencode = {
      driver = "acp",
      command = { "opencode", "acp" },
      description = "OpenCode CLI via ACP (OpenCode Go only)",
      model = "opencode-go/gpt-6-luna",
      env = { OPENCODE_CONFIG_CONTENT = '{"disabled_providers":["opencode"]}' },
    },
  },
})

keel.provider("agy", { model = "gemini-4-neon" })
keel.set("agent.pi_compat.mcp_tool_bridge", false)
keel.set("hux.tui.zen_width", 120)
keel.set("agent.tui.image_width_cells", 72)
"#;

        let mut cfg = Config::default();
        cfg.merge_lua_str(lua_src, Path::new("init.lua")).unwrap();
        cfg.validate().unwrap();

        assert_eq!(cfg.defaults.provider, "auto");
        assert_eq!(cfg.defaults.approval, ApprovalMode::Yolo);
        assert_eq!(cfg.defaults.hidden_models, ["pi:router/test"]);
        assert_eq!(cfg.defaults.ranking.len(), 3);
        assert_eq!(cfg.defaults.ranking[1].provider, "agy");
        assert_eq!(
            cfg.defaults.ranking[1].model.as_deref(),
            Some("gemini-4-neon")
        );
        assert_eq!(cfg.defaults.ranking[2].effort.as_deref(), Some("high"));
        assert_eq!(cfg.tui.theme, "tokyonight");
        assert!(!cfg.tui.zen_mode);
        assert_eq!(cfg.tui.zen_width, 120);
        assert_eq!(cfg.tui.show_images, Some(true));
        assert_eq!(cfg.tui.image_protocol.as_deref(), Some("kitty"));
        assert_eq!(cfg.tui.image_width_cells, Some(72));
        assert!(cfg.pi_compat.trust_project_pi);
        assert_eq!(cfg.pi_compat.ts_bridge, TsBridgeMode::Allowlist);
        assert!(!cfg.pi_compat.mcp_tool_bridge);

        let opencode = cfg.provider("opencode").unwrap();
        assert_eq!(opencode.model.as_deref(), Some("opencode-go/gpt-6-luna"));
        assert_eq!(
            opencode
                .env
                .get("OPENCODE_CONFIG_CONTENT")
                .map(String::as_str),
            Some(r#"{"disabled_providers":["opencode"]}"#)
        );
        // Built-in provider patched with just model keeps its built-in driver and command.
        let agy = cfg.provider("agy").unwrap();
        assert_eq!(agy.driver, DriverKind::Acp);
        assert_eq!(agy.command, vec!["agy", "acp"]);
        assert_eq!(agy.model.as_deref(), Some("gemini-4-neon"));
    }

    #[test]
    fn lua_config_file_and_project_override_layering() {
        let dir = std::env::temp_dir().join(format!("hux-lua-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let user_lua = dir.join("init.lua");
        std::fs::write(
            &user_lua,
            r#"
keel.set("agent.provider", "agy")
keel.set("agent.approval", "auto-edit")
keel.provider({
  name = "custom_acp",
  driver = "acp",
  command = { "custom-agent", "acp" },
})
"#,
        )
        .unwrap();

        let proj_lua = dir.join(".keel.lua");
        std::fs::write(
            &proj_lua,
            r#"
return {
  provider = "custom_acp",
  approval = "plan",
}
"#,
        )
        .unwrap();

        let cfg = Config::load(Some(&user_lua), Some(&dir)).unwrap();
        assert_eq!(cfg.defaults.provider, "custom_acp");
        assert_eq!(cfg.defaults.approval, ApprovalMode::Plan);
        assert_eq!(
            cfg.provider("custom_acp").unwrap().command,
            vec!["custom-agent", "acp"]
        );

        // Default rendered Lua parses cleanly back into Config.
        let mut rendered_cfg = Config::default();
        rendered_cfg
            .merge_lua_str(&Config::default().render_default_lua(), Path::new("init.lua"))
            .unwrap();
        rendered_cfg.validate().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lua_and_toml_autotitle_config_variants() {
        // 1. Table syntax in keel.agent({ autotitle = { ... } })
        let mut cfg = Config::default();
        cfg.merge_lua_str(
            r#"
keel.agent({
  autotitle = {
    enabled = true,
    from_harness = true,
    provider = "pi",
    model = "ai-router/claude-haiku-5-5",
    effort = "minimal",
    max_chars = 48,
    timeout_secs = 12,
  },
})
"#,
            Path::new("init.lua"),
        )
        .unwrap();
        cfg.validate().unwrap();
        assert!(cfg.autotitle.is_llm_configured());
        assert_eq!(cfg.autotitle.provider.as_deref(), Some("pi"));
        assert_eq!(cfg.autotitle.model.as_deref(), Some("ai-router/claude-haiku-5-5"));
        assert_eq!(cfg.autotitle.thinking_level().unwrap(), ThinkingLevel::Minimal);
        assert_eq!(cfg.autotitle.effective_max_chars(), 48);
        assert_eq!(cfg.autotitle.effective_timeout_secs(), 12);

        // 2. String shorthand syntax: autotitle = "claude:haiku off"
        let mut cfg2 = Config::default();
        cfg2.merge_lua_str(
            r#"keel.agent({ autotitle = "claude:haiku off" })"#,
            Path::new("init.lua"),
        )
        .unwrap();
        cfg2.validate().unwrap();
        assert!(cfg2.autotitle.enabled);
        assert_eq!(cfg2.autotitle.provider.as_deref(), Some("claude"));
        assert_eq!(cfg2.autotitle.model.as_deref(), Some("haiku"));
        assert_eq!(cfg2.autotitle.thinking_level().unwrap(), ThinkingLevel::Off);

        // 3. Boolean disable + dotted keel.set overrides
        let mut cfg3 = Config::default();
        cfg3.merge_lua_str(
            r#"
keel.agent({ autotitle = false })
keel.set("agent.autotitle.from_harness", false)
"#,
            Path::new("init.lua"),
        )
        .unwrap();
        cfg3.validate().unwrap();
        assert!(!cfg3.autotitle.enabled);
        assert!(!cfg3.autotitle.from_harness);
        assert!(!cfg3.autotitle.is_llm_configured());

        // 4. Dotted keel.set("agent.autotitle", "agy:gemini-2.5-flash")
        let mut cfg4 = Config::default();
        cfg4.merge_lua_str(
            r#"keel.set("agent.autotitle", "agy:gemini-2.5-flash")"#,
            Path::new("init.lua"),
        )
        .unwrap();
        cfg4.validate().unwrap();
        assert_eq!(cfg4.autotitle.provider.as_deref(), Some("agy"));
        assert_eq!(cfg4.autotitle.model.as_deref(), Some("gemini-2.5-flash"));
    }

    fn lua_cfg(src: &str) -> Result<Config> {
        let mut cfg = Config::default();
        cfg.merge_lua_str(src, Path::new("init.lua"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn target(provider: &str, model: &str, effort: Option<&str>) -> AutotitleTarget {
        AutotitleTarget {
            provider: Some(provider.to_owned()),
            model: Some(model.to_owned()),
            effort: effort.map(str::to_owned),
        }
    }

    #[test]
    fn autotitle_ranked_fallbacks_parse_in_every_form() {
        let haiku = target("pi", "ai-router/claude-haiku-5-5", Some("off"));
        let sonnet = target("pi", "ai-router/claude-sonnet-5-5", Some("off"));

        // 1. Fallbacks-only table: the list is the whole ranking.
        let cfg = lua_cfg(
            r#"
keel.agent({ autotitle = { fallbacks = {
  { provider = "pi", model = "ai-router/claude-haiku-5-5", effort = "off" },
  { provider = "pi", model = "ai-router/claude-sonnet-5-5", effort = "off" },
} } })
"#,
        )
        .unwrap();
        assert!(cfg.autotitle.is_llm_configured());
        assert_eq!(cfg.autotitle.primary_target(), None);
        assert_eq!(cfg.autotitle.targets(), vec![haiku.clone(), sonnet.clone()]);

        // 2. Primary + fallbacks (tables and shorthand strings); duplicates are dropped.
        let cfg = lua_cfg(
            r#"
keel.agent({ autotitle = {
  provider = "pi", model = "ai-router/claude-haiku-5-5", effort = "off",
  fallbacks = { "pi:ai-router/claude-haiku-5-5 off", "pi:ai-router/claude-sonnet-5-5 off", { model = "gemini-2.5-flash" } },
} })
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.autotitle.targets(),
            vec![
                haiku.clone(),
                sonnet.clone(),
                AutotitleTarget { model: Some("gemini-2.5-flash".into()), ..Default::default() },
            ]
        );

        // 3. Bare ranked list replaces an earlier primary target.
        let cfg = lua_cfg(
            r#"
keel.set("agent.autotitle", "claude:haiku")
keel.agent({ autotitle = {
  { provider = "pi", model = "ai-router/claude-haiku-5-5", effort = "off" },
  "pi:ai-router/claude-sonnet-5-5 off",
} })
"#,
        )
        .unwrap();
        assert!(cfg.autotitle.enabled);
        assert_eq!(cfg.autotitle.provider, None);
        assert_eq!(cfg.autotitle.targets(), vec![haiku.clone(), sonnet.clone()]);

        // 4. keel.set dotted fallbacks append after the existing primary; `{}` clears them.
        let cfg = lua_cfg(
            r#"
keel.set("agent.autotitle", "pi:ai-router/claude-haiku-5-5 off")
keel.set("agent.autotitle.fallbacks", { "pi:ai-router/claude-sonnet-5-5 off" })
"#,
        )
        .unwrap();
        assert_eq!(cfg.autotitle.targets(), vec![haiku.clone(), sonnet.clone()]);
        let cfg = lua_cfg(
            r#"
keel.set("agent.autotitle.fallbacks", { "pi:ai-router/claude-sonnet-5-5 off" })
keel.agent({ autotitle = { fallbacks = {} } })
"#,
        )
        .unwrap();
        assert_eq!(cfg.autotitle.fallbacks, []);
        assert!(!cfg.autotitle.is_llm_configured());

        // 5. Existing single-target forms still produce exactly one target; `{}` is a no-op.
        let cfg = lua_cfg(r#"keel.agent({ autotitle = "pi:ai-router/claude-haiku-5-5 off" })"#)
            .unwrap();
        assert_eq!(cfg.autotitle.targets(), vec![haiku.clone()]);
        let cfg = lua_cfg(
            r#"
keel.agent({ autotitle = { provider = "pi", model = "ai-router/claude-haiku-5-5", effort = "off" } })
keel.agent({ autotitle = {} })
"#,
        )
        .unwrap();
        assert_eq!(cfg.autotitle.targets(), vec![haiku.clone()]);

        // 6. TOML.
        let partial: PartialConfig = toml::from_str(
            r#"
[autotitle]
fallbacks = [
  { provider = "pi", model = "ai-router/claude-haiku-5-5", effort = "off" },
  "pi:ai-router/claude-sonnet-5-5 off",
]
"#,
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.apply_partial(partial).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.autotitle.targets(), vec![haiku, sonnet]);
    }

    #[test]
    fn autotitle_ranked_fallbacks_validate_each_entry() {
        let bad_provider = lua_cfg(
            r#"keel.agent({ autotitle = { fallbacks = { { provider = "pi", model = "m" }, { provider = "nope", model = "m" } } } })"#,
        )
        .unwrap_err();
        assert!(matches!(bad_provider, CoreError::UnknownProvider(ref p) if p == "nope"), "{bad_provider}");

        let bad_effort = lua_cfg(
            r#"keel.agent({ autotitle = { fallbacks = { { provider = "pi", model = "m", effort = "turbo" } } } })"#,
        )
        .unwrap_err();
        assert!(bad_effort.to_string().contains("invalid thinking level"), "{bad_effort}");

        // Shorthand strings are checked while merging, like `autotitle = "nope:m"`.
        let bad_shorthand =
            lua_cfg(r#"keel.agent({ autotitle = { fallbacks = { "nope:m" } } })"#).unwrap_err();
        assert!(bad_shorthand.to_string().contains("nope"), "{bad_shorthand}");

        // Typos inside an entry are rejected rather than silently ignored.
        assert!(lua_cfg(r#"keel.agent({ autotitle = { fallbacks = { { provder = "pi" } } } })"#).is_err());

        // Disabled autotitle skips target validation, matching the single-target form.
        let mut cfg = Config::default();
        cfg.autotitle.enabled = false;
        cfg.autotitle.fallbacks = vec![target("nope", "m", Some("turbo"))];
        cfg.validate().unwrap();
        assert!(!cfg.autotitle.is_llm_configured());
    }

    #[test]
    fn conversation_is_opt_in_and_configurable() {
        let cfg = Config::default();
        assert!(!cfg.conversation.enabled);
        let target = cfg.presenter_target(&cfg.conversation.presenter).unwrap();
        assert_eq!(
            (target.provider.as_str(), target.model.as_deref(), target.effort.as_deref()),
            ("pi", Some("ai-router/gpt-6-luna"), Some("off"))
        );

        // The main agent's model and the presenter are independent.
        let cfg = lua_cfg(
            r#"keel.agent({ provider = "pi", model = "ai-router/claude-opus-5-5",
                conversation = { enabled = true, presenter = "claude:haiku", ack_after_secs = 9 } })"#,
        )
        .unwrap();
        assert!(cfg.conversation.enabled);
        assert_eq!(cfg.defaults.model.as_deref(), Some("ai-router/claude-opus-5-5"));
        assert_eq!(cfg.conversation.presenter, "claude:haiku");
        assert_eq!((cfg.conversation.ack_after_secs, cfg.conversation.max_updates), (9, 5));

        let cfg = lua_cfg("keel.agent({ conversation = true })").unwrap();
        assert!(cfg.conversation.enabled);
        assert_eq!(cfg.conversation.presenter, DEFAULT_PRESENTER);
        let cfg = lua_cfg(r#"keel.agent({ conversation = "claude:haiku off" })"#).unwrap();
        assert!(cfg.conversation.enabled);
        assert_eq!(cfg.conversation.presenter, "claude:haiku off");
        let cfg = lua_cfg(
            r#"keel.agent({ conversation = true }) keel.set("agent.conversation.max_updates", 0) keel.set("agent.conversation", false)"#,
        )
        .unwrap();
        assert!(!cfg.conversation.enabled);
        assert_eq!(cfg.conversation.max_updates, 0);

        // Providers that cannot drop their tools, unknown providers and typos are refused.
        for bad in [r#""codex:gpt""#, r#""nope:m""#, "{ enabled = true, ack = 3 }"] {
            assert!(lua_cfg(&format!("keel.agent({{ conversation = {bad} }})")).is_err(), "{bad}");
        }
    }

    #[test]
    fn example_init_lua_autotitle_ranking_loads() {
        let mut cfg = Config::default();
        cfg.merge_lua_str(
            include_str!("../../../examples/init.lua"),
            Path::new("init.lua"),
        )
        .unwrap();
        cfg.validate().unwrap();
        let models: Vec<_> = cfg
            .autotitle
            .targets()
            .into_iter()
            .filter_map(|t| t.model)
            .collect();
        assert_eq!(models, ["example/fast", "example/backup"]);
    }
}
