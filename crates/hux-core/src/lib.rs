#[cfg(unix)]
pub mod agents_md;
#[cfg(not(unix))]
pub mod agents_md {
    // Native instruction sync relies on Unix file ownership and advisory locks.
    pub fn warn_on_launch(_: &str, _: &crate::ProviderConfig) {}
}
pub mod chat;
pub mod config;
pub mod model_visibility;
pub mod driver;
pub mod error;
pub mod events;
pub mod herdr;
pub mod inbox;
mod lua_config;
pub mod store;

pub use config::{
    ApprovalMode, AutotitleConfig, AutotitleTarget, Config, ConversationConfig, DefaultsConfig, DriverKind, PiCompatConfig,
    ProviderConfig, ProviderTarget, RankedProvider, ThinkingLevel, TsBridgeMode, TuiConfig,
    format_provider_target_label,
};
pub use driver::{
    DriverFactory, DriverSession, McpServerSpec, ModelInfo, ProviderDriver, SessionStartOptions,
};
pub use error::{CoreError, Result};
pub use events::{
    ApprovalDecision, ApprovalOption, ApprovalOptionKind, ApprovalRequest, DriverCapabilities,
    ImageAttachment, ProviderHealth, RateLimitInfo, RuntimeEvent, SlashCommandInfo, StopReason,
    ToolCallStatus, UiDialogKind, UiDialogRequest, UiDialogResponse, UiWidgetPlacement, UsageStats,
};
pub use herdr::{HerdrAgentState, HerdrConfig, HerdrReporter};
pub use inbox::{
    AgentDeliverRequest, AgentDeliverResult, AgentInbox, AgentMessageSender, DeliveryMode,
    DeliveryOutcome, IncomingAgentMessage, IncomingChatAction, IncomingChatSnapshot, InboxRequest,
    format_pane_message, inbox_socket_path_for,
    parse_pane_message,
};
pub use store::{
    INTERRUPTED_TURN_NOTE, ProviderCooldown, SessionMessage, SessionRecord, SessionStore,
    TurnPart, TurnStatus,
};
