pub mod acp;
mod auto;
pub mod autotitle;
mod selection;
pub use selection::{StartedSession, discover_models, start_selected};
pub mod claude;
pub mod codex;
pub mod pi_rpc;
pub mod presenter;
pub mod process;
pub mod registry;

pub use acp::AcpDriver;
pub use autotitle::{
    ResolvedAutotitleTarget, build_autotitle_prompt, fallback_title_from_prompt, generate_title,
    is_trivial_greeting, resolve_autotitle_target, resolve_autotitle_targets, sanitize_title,
};
pub use claude::ClaudeDriver;
pub use codex::CodexDriver;
pub use pi_rpc::PiRpcDriver;
pub use registry::{DefaultDriverFactory, check_providers_health};
