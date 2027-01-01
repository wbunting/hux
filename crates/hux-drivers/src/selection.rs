use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hux_core::{
    ApprovalMode, Config, CoreError, DriverFactory, DriverKind, DriverSession, McpServerSpec,
    ModelInfo, Result, RuntimeEvent, SessionStartOptions,
};
use hux_pi_compat::{BridgeAction, PiCompatRegistry, PiExtensionBridge};
use tokio::sync::mpsc;

pub struct StartedSession {
    pub driver: Arc<dyn DriverSession>,
    pub events: mpsc::UnboundedReceiver<RuntimeEvent>,
    pub kind: Option<DriverKind>,
    pub bridge: Option<Arc<PiExtensionBridge>>,
    pub bridge_events: Option<mpsc::UnboundedReceiver<BridgeAction>>,
}

// Embed the short skill so every provider gets it, including auto fallbacks
// and installations without Pi skill discovery. A socket alone has no anchor.
fn add_html_skill(opts: &mut SessionStartOptions, has_block: bool) {
    if !has_block || opts.ephemeral {
        return;
    }
    let context = opts.system_context.get_or_insert_with(String::new);
    if !context.is_empty() {
        context.push_str("\n\n");
    }
    context.push_str(include_str!("keel-html.md").trim());
}

/// Automatically wire the `keel mcp` stdio server into agent sessions launched
/// inside Keel (`KEEL_BLOCK` or `KEEL_SOCKET` present), unless disabled with
/// `KEEL_DISABLE_MCP=1` or for ephemeral helper sessions (like auto-titling).
fn maybe_attach_keel_mcp(opts: &mut SessionStartOptions) {
    if opts.ephemeral || opts.mcp_servers.iter().any(|s| s.name == "keel") {
        return;
    }
    if std::env::var("KEEL_DISABLE_MCP")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return;
    }
    let has_keel_env = std::env::var_os("KEEL_BLOCK").is_some_and(|v| !v.is_empty())
        || std::env::var_os("KEEL_SOCKET").is_some_and(|v| !v.is_empty());
    if !has_keel_env {
        return;
    }
    let command = std::env::current_exe()
        .ok()
        .map(|p| p.with_file_name("keel"))
        .filter(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "keel".to_owned());
    let mut env = BTreeMap::new();
    for key in ["KEEL_SOCKET", "KEEL_BLOCK", "KEEL_SERVER", "KEEL_CONFIG", "KEEL_CLIENT"] {
        if let Ok(val) = std::env::var(key)
            && !val.is_empty()
        {
            env.insert(key.to_owned(), val);
        }
    }
    opts.mcp_servers.push(McpServerSpec {
        name: "keel".to_owned(),
        command,
        args: vec!["mcp".to_owned()],
        env,
    });
}

/// Query one provider in a temporary session, without switching the active agent.
pub async fn discover_models(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    provider: &str,
    cwd: &Path,
    timeout: Duration,
) -> Result<Vec<ModelInfo>> {
    let cfg = config.provider(provider)?;
    let mut opts = SessionStartOptions::new(
        provider.to_owned(),
        cwd.to_path_buf(),
        ApprovalMode::Plan,
        cfg.model.clone().or_else(|| config.defaults.model.clone()),
        None,
    );
    opts.require_model = false;
    // Keep extensions enabled: Pi extensions can register additional models.
    tokio::time::timeout(timeout, async {
        let (driver, _events) = factory.start(provider, cfg, opts).await?;
        let models = driver.list_models().await;
        let _ = driver.close().await;
        models
    })
    .await
    .map_err(|_| CoreError::Protocol {
        provider: provider.to_owned(),
        message: format!("model discovery timed out after {}s", timeout.as_secs()),
    })?
}

/// The same selection/launch path for interactive, headless and proxied sessions.
pub async fn start_selected(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    compat: &PiCompatRegistry,
    mut opts: SessionStartOptions,
) -> Result<StartedSession> {
    maybe_attach_keel_mcp(&mut opts);
    add_html_skill(
        &mut opts,
        std::env::var_os("KEEL_BLOCK").is_some_and(|id| !id.is_empty()),
    );
    if opts.provider_name == "auto" {
        let (driver, events) = super::auto::start(config, factory.clone(), compat, opts).await?;
        return Ok(StartedSession {
            driver,
            events,
            kind: None,
            bridge: None,
            bridge_events: None,
        });
    }
    let name = opts.provider_name.clone();
    let cfg = config.provider(&name)?;
    if !opts.ephemeral { hux_core::agents_md::warn_on_launch(&name, cfg); }
    opts.model = opts
        .model
        .or_else(|| cfg.model.clone())
        .or_else(|| config.defaults.model.clone());
    let pair = compat
        .prepare_session(&config.pi_compat, cfg.driver, &mut opts)
        .await;
    let (bridge, bridge_events) = pair.map_or((None, None), |(b, rx)| (Some(b), Some(rx)));
    match factory.start(&name, cfg, opts).await {
        Ok((driver, events)) => Ok(StartedSession {
            driver,
            events,
            kind: Some(cfg.driver),
            bridge,
            bridge_events,
        }),
        Err(err) => {
            if let Some(b) = bridge {
                b.shutdown().await;
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_skill_requires_a_pane_and_preserves_existing_context() {
        let mut opts = SessionStartOptions::new(
            "auto".into(),
            ".".into(),
            hux_core::ApprovalMode::Ask,
            None,
            None,
        );
        opts.system_context = Some("prior".into());
        add_html_skill(&mut opts, false);
        opts.ephemeral = true;
        add_html_skill(&mut opts, true);
        assert_eq!(opts.system_context.as_deref(), Some("prior"));
        opts.ephemeral = false;
        add_html_skill(&mut opts, true);
        let context = opts.system_context.unwrap();
        assert!(context.starts_with("prior\n\n"));
        assert!(context.contains("keel html --preview"));
        assert!(context.contains("```email-draft"));
        assert!(context.contains("message-draft"));
    }
}
