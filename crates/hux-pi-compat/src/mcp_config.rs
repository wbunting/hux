//! Import Pi's declarative MCP servers without requiring a running Pi extension host.
use std::{collections::BTreeMap, path::Path};

use hux_core::{McpServerSpec, SessionStartOptions, config::expand_tilde, driver::HttpMcpServer};
use serde_json::Value;

fn overlay(dir: &Path, servers: &mut BTreeMap<String, (String, Value)>) {
    let path = dir.join("mcp.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(path = %path.display(), %e, "cannot read MCP config");
            return;
        }
    };
    let Ok(mut doc) = serde_json::from_slice::<Value>(&bytes) else {
        tracing::warn!(path = %path.display(), "invalid MCP JSON");
        return;
    };
    let Some(entries) = doc.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return;
    };
    for (name, entry) in entries {
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            tracing::warn!(path = %path.display(), "invalid MCP server name");
            continue;
        }
        let key = name.replace('-', "_");
        // Pi permits a project to override exposure/enabled without restating the transport.
        if entry.is_object()
            && ["type", "url", "command"]
                .iter()
                .all(|k| entry.get(k).is_none())
            && let Some((_, base)) = servers.get_mut(&key)
            && base.is_object()
        {
            for field in ["enabled", "exposure", "toolExposure"] {
                if let Some(value) = entry.get_mut(field) {
                    base[field] = value.take();
                }
            }
        } else {
            servers.insert(key, (name.clone(), entry.take()));
        }
    }
}

fn expand(value: &str) -> String {
    if value.starts_with("~/") {
        expand_tilde(Path::new(value))
            .to_string_lossy()
            .into_owned()
    } else {
        value.to_owned()
    }
}

// Never execute shell substitutions or log values (they may contain credentials).
fn variables(entry: &Value, field: &str) -> Option<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    let Some(map) = entry.get(field) else {
        return Some(values);
    };
    for (key, raw) in map.as_object()? {
        let mut rest = raw.as_str()?;
        if rest.starts_with('!') {
            return None;
        }
        let mut value = String::new();
        while let Some((prefix, tail)) = rest.split_once("${") {
            let (var, suffix) = tail.split_once('}')?;
            if var.is_empty() || !var.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
                return None;
            }
            value.push_str(prefix);
            value.push_str(&std::env::var(var).ok()?);
            rest = suffix;
        }
        value.push_str(rest);
        values.insert(key.clone(), value);
    }
    Some(values)
}

fn append(name: &str, entry: &Value, opts: &mut SessionStartOptions) -> Option<()> {
    let kind = entry.get("type").map_or(Some(""), Value::as_str)?;
    if ["auth", "oauth", "cwd"]
        .iter()
        .any(|key| entry.get(key).is_some())
    {
        return None;
    }
    if let Some(url) = entry.get("url") {
        let url = url.as_str()?;
        if !matches!(kind, "" | "http" | "streamable-http")
            || entry.get("command").is_some()
            || !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return None;
        }
        opts.http_mcp_servers.push(HttpMcpServer {
            name: name.into(),
            url: url.into(),
            headers: variables(entry, "headers")?,
        });
    } else {
        let command = entry.get("command")?.as_str()?;
        if !matches!(kind, "" | "stdio") || command.trim().is_empty() {
            return None;
        }
        let mut args = Vec::new();
        if let Some(raw) = entry.get("args") {
            for arg in raw.as_array()? {
                args.push(expand(arg.as_str()?));
            }
        }
        opts.mcp_servers.push(McpServerSpec {
            name: name.into(),
            command: expand(command),
            args,
            env: variables(entry, "env")?,
        });
    }
    Some(())
}

pub(super) fn attach(dir: Option<&Path>, trust_project: bool, opts: &mut SessionStartOptions) {
    let mut servers = BTreeMap::new();
    if let Some(dir) = dir {
        overlay(dir, &mut servers);
    }
    if trust_project {
        overlay(&opts.cwd.join(".pi"), &mut servers);
    }
    for (key, (name, entry)) in servers {
        // Explicit client, Keel and extension registrations own their names.
        if opts
            .mcp_servers
            .iter()
            .any(|s| s.name.replace('-', "_") == key)
            || opts
                .http_mcp_servers
                .iter()
                .any(|s| s.name.replace('-', "_") == key)
            || entry.get("enabled").is_some_and(|v| v != true)
            || entry["disabled"] == true
            || entry["exposure"] == "hidden"
        {
            continue;
        }
        // Native harnesses cannot enforce Pi's per-tool visibility restrictions.
        if entry["toolExposure"]
            .as_object()
            .is_some_and(|m| m.values().any(|v| v == "hidden"))
            || append(&name, &entry, opts).is_none()
        {
            tracing::warn!(server = %name, "skipping unsupported or invalid Pi MCP server");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PiCompatRegistry;
    use hux_core::{ApprovalMode, DriverKind, PiCompatConfig, TsBridgeMode};
    use serde_json::json;

    #[tokio::test]
    async fn imports_servers_without_sidecar_and_respects_session_boundaries() {
        let root = std::env::temp_dir().join(format!("hux-mcp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".pi")).unwrap();
        std::fs::write(
            root.join("mcp.json"),
            json!({"mcpServers": {
                "one": {"command":"node", "args":["one.js"], "env":{"MODE":"test"}},
                "two": {"command":"second"},
                "web": {"url":"https://test.invalid/mcp", "headers":{"X-Test":"ok"}},
                "client-server": {"command":"not-client"},
                "disabled": {"command":"off", "enabled":false},
                "hidden": {"command":"no", "toolExposure":{"private":"hidden"}},
                "bad": {"command":"bad", "args":[42]},
                "oauth": {"url":"https://test.invalid", "oauth":{}},
                "shell": {"command":"bad", "env":{"TOKEN":"!no"}}
            }})
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join(".pi/mcp.json"), json!({"mcpServers": {
            "one": {"enabled":false}, "two":{"command":"replacement"}, "project":{"command":"project"}
        }}).to_string()).unwrap();
        let mut cfg = PiCompatConfig {
            pi_agent_dir: Some(root.clone()),
            ts_bridge: TsBridgeMode::Off,
            ..Default::default()
        };
        let registry = PiCompatRegistry::load(&cfg, &root);
        let mut base =
            SessionStartOptions::new("test".into(), root.clone(), ApprovalMode::Ask, None, None);
        base.mcp_servers.push(McpServerSpec {
            name: "client_server".into(),
            command: "client".into(),
            args: vec![],
            env: BTreeMap::new(),
        });
        for driver in [
            DriverKind::Acp,
            DriverKind::ClaudeStreamJson,
            DriverKind::CodexAppServer,
        ] {
            let mut opts = base.clone();
            registry.prepare_session(&cfg, driver, &mut opts).await;
            assert_eq!(
                opts.mcp_servers
                    .iter()
                    .map(|s| s.command.as_str())
                    .collect::<Vec<_>>(),
                ["client", "node", "second"]
            );
            assert_eq!(opts.mcp_servers[1].args, ["one.js"]);
            assert_eq!(opts.mcp_servers[1].env["MODE"], "test");
            assert_eq!(opts.http_mcp_servers.len(), 1);
            assert_eq!(opts.http_mcp_servers[0].headers["X-Test"], "ok");
        }
        cfg.trust_project_pi = true;
        let mut opts = base.clone();
        registry
            .prepare_session(&cfg, DriverKind::Acp, &mut opts)
            .await;
        assert_eq!(
            opts.mcp_servers
                .iter()
                .map(|s| s.command.as_str())
                .collect::<Vec<_>>(),
            ["client", "project", "replacement"]
        );
        for (driver, ephemeral, enabled) in [
            (DriverKind::PiRpc, false, true),
            (DriverKind::Acp, true, true),
            (DriverKind::Acp, false, false),
        ] {
            let mut opts = base.clone();
            opts.ephemeral = ephemeral;
            cfg.mcp_tool_bridge = enabled;
            registry.prepare_session(&cfg, driver, &mut opts).await;
            assert_eq!(opts.mcp_servers.len(), 1);
            assert!(opts.http_mcp_servers.is_empty());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
