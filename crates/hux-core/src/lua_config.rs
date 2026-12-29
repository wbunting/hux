//! Evaluate Keel's unified Lua configuration (`~/.config/keel/init.lua`,
//! `.keel.lua`, `.hux.lua`) to extract agent / `hux` settings.
//!
//! Desktop-only `rex.*` / `keel.*` APIs (key bindings, modes, UI prompts, host
//! declarations, custom actions) are stubbed so a single `~/.config/keel/init.lua`
//! works cleanly in both `keel-desktop` and `hux`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use mlua::{Lua, LuaSerdeExt, Table, Value as LuaValue};
use serde::Deserialize;

use crate::config::{
    ApprovalMode, PartialAutotitleConfig, PartialAutotitleTarget, PartialConfig, PartialConversationConfig, PartialDefaults, PartialPiCompatConfig,
    PartialProviderConfig, PartialTuiConfig, RankedProvider, TsBridgeMode,
};
use crate::error::{CoreError, Result};

/// Lua value accepted for `autotitle = ...` inside `keel.agent({ ... })`:
/// - `boolean`: enable/disable auto-titling
/// - `string`: `"off"` / `"none"` / `"false"` to disable, `"on"` / `"true"` to enable,
///   or a provider/model target shorthand like `"pi:ai-router/claude-haiku-5-5"`
/// - `list`: ranked targets tried in order, each a `{ provider, model, effort }` table or a
///   shorthand string; replaces the primary target and any previous fallbacks
/// - `table`: full `PartialAutotitleConfig` table (`fallbacks = { ... }` appends ranked
///   targets after the table's `provider`/`model`)
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LuaAutotitleValue {
    Bool(bool),
    Str(String),
    List(Vec<PartialAutotitleTarget>),
    Table(PartialAutotitleConfig),
}

impl LuaAutotitleValue {
    fn into_partial(self) -> PartialAutotitleConfig {
        match self {
            Self::Bool(enabled) => PartialAutotitleConfig {
                enabled: Some(enabled),
                ..Default::default()
            },
            Self::Str(raw) => {
                let trimmed = raw.trim();
                match trimmed.to_ascii_lowercase().as_str() {
                    "" | "off" | "false" | "none" | "disabled" => PartialAutotitleConfig {
                        enabled: Some(false),
                        ..Default::default()
                    },
                    "on" | "true" | "enabled" => PartialAutotitleConfig {
                        enabled: Some(true),
                        ..Default::default()
                    },
                    _ => PartialAutotitleConfig {
                        enabled: Some(true),
                        target: Some(trimmed.to_owned()),
                        ..Default::default()
                    },
                }
            }
            // A bare ranked list owns the whole ranking: clear the primary target.
            Self::List(targets) => PartialAutotitleConfig {
                enabled: Some(true),
                provider: Some(String::new()),
                model: Some(String::new()),
                effort: Some(String::new()),
                fallbacks: Some(targets),
                ..Default::default()
            },
            Self::Table(tbl) => tbl,
        }
    }
}

/// `conversation = true | "provider:model effort" | { ... }`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LuaConversationValue {
    Bool(bool),
    Presenter(String),
    Table(PartialConversationConfig),
}

impl LuaConversationValue {
    fn into_partial(self) -> PartialConversationConfig {
        match self {
            Self::Bool(enabled) => PartialConversationConfig {
                enabled: Some(enabled),
                ..Default::default()
            },
            Self::Presenter(target) => PartialConversationConfig {
                enabled: Some(true),
                presenter: Some(target),
                ..Default::default()
            },
            Self::Table(table) => table,
        }
    }
}

/// Top-level table accepted by `keel.agent({ ... })`, `keel.hux({ ... })`,
/// or returned directly from a standalone `.keel.lua` / `.hux.lua` file.
#[derive(Debug, Default, Deserialize)]
struct LuaAgentTable {
    instructions: Option<PathBuf>,
    instruction_destinations: Option<BTreeMap<String, PathBuf>>,
    #[serde(default)]
    defaults: Option<PartialDefaults>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    ranking: Option<Vec<RankedProvider>>,
    #[serde(default, alias = "hiddenModels")]
    hidden_models: Option<Vec<String>>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    approval: Option<ApprovalMode>,
    #[serde(default)]
    store: Option<PathBuf>,
    #[serde(default)]
    tui: Option<PartialTuiConfig>,
    #[serde(default)]
    autotitle: Option<LuaAutotitleValue>,
    #[serde(default)]
    conversation: Option<LuaConversationValue>,
    #[serde(default)]
    pi_compat: Option<PartialPiCompatConfig>,
    #[serde(default)]
    providers: Option<BTreeMap<String, PartialProviderConfig>>,
}

impl LuaAgentTable {
    fn into_partial(self) -> PartialConfig {
        let mut defaults = self.defaults.unwrap_or_default();
        if self.hidden_models.is_some() {
            defaults.hidden_models = self.hidden_models;
        }
        let has_top_defaults = self.provider.is_some()
            || defaults.hidden_models.is_some()
            || self.ranking.is_some()
            || self.model.is_some()
            || self.approval.is_some()
            || self.store.is_some();
        if let Some(p) = self.provider {
            defaults.provider = Some(p);
        }
        if let Some(r) = self.ranking {
            defaults.ranking = Some(r);
        }
        if let Some(m) = self.model {
            defaults.model = Some(m);
        }
        if let Some(a) = self.approval {
            defaults.approval = Some(a);
        }
        if let Some(s) = self.store {
            defaults.store = Some(s);
        }
        let defaults = if has_top_defaults
            || defaults.provider.is_some()
            || defaults.ranking.is_some()
            || defaults.model.is_some()
            || defaults.approval.is_some()
            || defaults.store.is_some()
        {
            Some(defaults)
        } else {
            None
        };
        PartialConfig {
            instructions: self.instructions,
            instruction_destinations: self.instruction_destinations,
            defaults,
            tui: self.tui,
            autotitle: self.autotitle.map(LuaAutotitleValue::into_partial),
            conversation: self.conversation.map(LuaConversationValue::into_partial),
            pi_compat: self.pi_compat,
            providers: self.providers,
        }
    }
}

/// Evaluate Lua source from `path` and return all collected [`PartialConfig`] overlays
/// in the order they were declared.
pub(crate) fn eval_lua_config(src: &str, path: &Path) -> Result<Vec<PartialConfig>> {
    eval_inner(src, path).map_err(|err| CoreError::LuaConfigParse {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

fn eval_inner(src: &str, path: &Path) -> mlua::Result<Vec<PartialConfig>> {
    let lua = Lua::new();
    let partials: Rc<RefCell<Vec<PartialConfig>>> = Rc::default();

    let api = lua.create_table()?;
    install_desktop_stubs(&lua, &api)?;

    // keel.agent(tbl) / keel.hux(tbl) (also on rex.*)
    {
        let partials = Rc::clone(&partials);
        let f = lua.create_function(move |lua, val: LuaValue| {
            if !matches!(val, LuaValue::Table(_)) {
                return Err(mlua::Error::runtime(
                    "keel.agent(...) expects a configuration table",
                ));
            }
            let table: LuaAgentTable = lua.from_value(val)?;
            partials.borrow_mut().push(table.into_partial());
            Ok(())
        })?;
        api.set("agent", f.clone())?;
        api.set("hux", f)?;
    }

    // keel.provider(name, tbl) or keel.provider({ name = "...", ... })
    {
        let partials = Rc::clone(&partials);
        let f = lua.create_function(
            move |lua, (first, second): (LuaValue, Option<LuaValue>)| {
                let (name, cfg_val) = match (first, second) {
                    (LuaValue::String(name), Some(val @ LuaValue::Table(_))) => {
                        (name.to_str()?.to_owned(), val)
                    }
                    (LuaValue::Table(tbl), None | Some(LuaValue::Nil)) => {
                        let name: String = tbl.get("name").map_err(|_| {
                            mlua::Error::runtime(
                                "keel.provider({ name = ..., ... }) requires a string 'name' field",
                            )
                        })?;
                        (name, LuaValue::Table(tbl))
                    }
                    _ => {
                        return Err(mlua::Error::runtime(
                            "keel.provider(name, table) or keel.provider({ name = ..., ... })",
                        ));
                    }
                };
                if name.trim().is_empty() {
                    return Err(mlua::Error::runtime("provider name cannot be empty"));
                }
                let entry: PartialProviderConfig = lua.from_value(cfg_val)?;
                let mut providers = BTreeMap::new();
                providers.insert(name, entry);
                partials.borrow_mut().push(PartialConfig {
                    providers: Some(providers),
                    ..Default::default()
                });
                Ok(())
            },
        )?;
        api.set("provider", f)?;
    }

    // keel.set(key, value) / rex.set(key, value)
    {
        let partials = Rc::clone(&partials);
        api.set(
            "set",
            lua.create_function(move |lua, (key, value): (String, LuaValue)| {
                if let Some(partial) = parse_set_entry(lua, &key, value)? {
                    partials.borrow_mut().push(partial);
                }
                Ok(())
            })?,
        )?;
    }

    // Install both `rex` and `keel` globals pointing to the same API table.
    lua.globals().set("rex", api.clone())?;
    lua.globals().set("hux", api.clone())?;
    lua.globals().set("keel", api)?;

    // Allow `require(...)` to resolve sibling modules next to `init.lua`.
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(pkg) = lua.globals().get::<Table>("package")
        && let Ok(old) = pkg.get::<String>("path")
    {
        let mut paths = format!("{0}/?.lua;{0}/?/init.lua;{0}/lua/?.lua;{0}/lua/?/init.lua;",dir.display());
        let mut packages: Vec<_> = std::fs::read_dir(dir.join("plugins")).into_iter().flatten().flatten()
            .map(|e| e.path()).filter(|p|p.is_dir()).collect();
        packages.sort();
        for package in packages {
            paths.push_str(&format!("{0}/lua/?.lua;{0}/lua/?/init.lua;", package.display()));
        }
        let _ = pkg.set("path", paths + &old);
    }

    let returned: LuaValue = lua
        .load(src)
        .set_name(path.display().to_string())
        .eval()?;
    if matches!(returned, LuaValue::Table(_)) {
        let table: LuaAgentTable = lua.from_value(returned)?;
        partials.borrow_mut().push(table.into_partial());
    }

    let out = partials.borrow_mut().drain(..).collect();
    Ok(out)
}

fn parse_set_entry(lua: &Lua, key: &str, value: LuaValue) -> mlua::Result<Option<PartialConfig>> {
    let suffix = key
        .strip_prefix("agent.")
        .or_else(|| key.strip_prefix("hux."));
    let Some(suffix) = suffix else {
        // Desktop-only keys (`font.size`, `theme`, `sidebar.visible`, etc.) are ignored here.
        return Ok(None);
    };

    let mut partial = PartialConfig::default();
    match suffix {
        "instructions" => partial.instructions = lua.from_value(value)?,
        "instruction_destinations" => partial.instruction_destinations = Some(lua.from_value(value)?),
        "provider" => {
            let p: String = lua.from_value(value)?;
            partial.defaults = Some(PartialDefaults {
                provider: Some(p),
                ..Default::default()
            });
        }
        "model" => {
            let m: Option<String> = lua.from_value(value)?;
            partial.defaults = Some(PartialDefaults {
                model: m,
                ..Default::default()
            });
        }
        "approval" => {
            let a: ApprovalMode = lua.from_value(value)?;
            partial.defaults = Some(PartialDefaults {
                approval: Some(a),
                ..Default::default()
            });
        }
        "store" => {
            let s: Option<PathBuf> = lua.from_value(value)?;
            partial.defaults = Some(PartialDefaults {
                store: s,
                ..Default::default()
            });
        }
        "ranking" => {
            let r: Vec<RankedProvider> = lua.from_value(value)?;
            partial.defaults = Some(PartialDefaults {
                ranking: Some(r),
                ..Default::default()
            });
        }
        _ if suffix.starts_with("tui.") => {
            let mut tui = PartialTuiConfig::default();
            match &suffix[4..] {
                "theme" => tui.theme = Some(lua.from_value(value)?),
                "zen_mode" => tui.zen_mode = Some(lua.from_value(value)?),
                "zen_width" => tui.zen_width = Some(lua.from_value(value)?),
                "show_images" => tui.show_images = Some(lua.from_value(value)?),
                "image_protocol" => tui.image_protocol = Some(lua.from_value(value)?),
                "image_width_cells" => tui.image_width_cells = Some(lua.from_value(value)?),
                other => return Err(mlua::Error::runtime(format!("unknown agent.tui setting '{other}'"))),
            }
            partial.tui = Some(tui);
        }
        "autotitle" => {
            let at: LuaAutotitleValue = lua.from_value(value)?;
            partial.autotitle = Some(at.into_partial());
        }
        _ if suffix.starts_with("autotitle.") => {
            let field = &suffix["autotitle.".len()..];
            let mut at = PartialAutotitleConfig::default();
            match field {
                "enabled" => at.enabled = Some(lua.from_value(value)?),
                "from_harness" => at.from_harness = Some(lua.from_value(value)?),
                "provider" => at.provider = lua.from_value(value)?,
                "model" => at.model = lua.from_value(value)?,
                "effort" => at.effort = lua.from_value(value)?,
                "fallbacks" => at.fallbacks = Some(lua.from_value(value)?),
                "prompt" => at.prompt = lua.from_value(value)?,
                "max_chars" => at.max_chars = Some(lua.from_value(value)?),
                "timeout_secs" => at.timeout_secs = Some(lua.from_value(value)?),
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "unknown agent.autotitle setting '{other}'"
                    )));
                }
            }
            partial.autotitle = Some(at);
        }
        "conversation" => {
            let c: LuaConversationValue = lua.from_value(value)?;
            partial.conversation = Some(c.into_partial());
        }
        _ if suffix.starts_with("conversation.") => {
            let field = &suffix["conversation.".len()..];
            let mut c = PartialConversationConfig::default();
            match field {
                "enabled" => c.enabled = Some(lua.from_value(value)?),
                "presenter" => c.presenter = lua.from_value(value)?,
                "ack_after_secs" => c.ack_after_secs = Some(lua.from_value(value)?),
                "update_every_secs" => c.update_every_secs = Some(lua.from_value(value)?),
                "max_updates" => c.max_updates = Some(lua.from_value(value)?),
                "timeout_secs" => c.timeout_secs = Some(lua.from_value(value)?),
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "unknown agent.conversation setting '{other}'"
                    )));
                }
            }
            partial.conversation = Some(c);
        }
        "pi_compat" => {
            let pi: PartialPiCompatConfig = lua.from_value(value)?;
            partial.pi_compat = Some(pi);
        }
        "providers" => {
            let providers: BTreeMap<String, PartialProviderConfig> = lua.from_value(value)?;
            partial.providers = Some(providers);
        }
        _ if suffix.starts_with("pi_compat.") => {
            let field = &suffix["pi_compat.".len()..];
            let mut pi = PartialPiCompatConfig::default();
            match field {
                "enabled" => pi.enabled = Some(lua.from_value(value)?),
                "discover_pi_dir" => pi.discover_pi_dir = Some(lua.from_value(value)?),
                "pi_agent_dir" => pi.pi_agent_dir = lua.from_value(value)?,
                "trust_project_pi" => pi.trust_project_pi = Some(lua.from_value(value)?),
                "skills" => pi.skills = Some(lua.from_value(value)?),
                "prompts" => pi.prompts = Some(lua.from_value(value)?),
                "themes" => pi.themes = Some(lua.from_value(value)?),
                "ts_bridge" => pi.ts_bridge = Some(lua.from_value::<TsBridgeMode>(value)?),
                "mcp_tool_bridge" => pi.mcp_tool_bridge = Some(lua.from_value(value)?),
                "extra_packages" => pi.extra_packages = Some(lua.from_value(value)?),
                "extra_skills" => pi.extra_skills = Some(lua.from_value(value)?),
                "extra_prompts" => pi.extra_prompts = Some(lua.from_value(value)?),
                "extra_themes" => pi.extra_themes = Some(lua.from_value(value)?),
                "extra_extensions" => pi.extra_extensions = Some(lua.from_value(value)?),
                "enabled_extensions" => pi.enabled_extensions = Some(lua.from_value(value)?),
                "disabled_extensions" => pi.disabled_extensions = Some(lua.from_value(value)?),
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "unknown agent.pi_compat setting '{other}'"
                    )));
                }
            }
            partial.pi_compat = Some(pi);
        }
        other => {
            return Err(mlua::Error::runtime(format!(
                "unknown agent setting '{other}'"
            )));
        }
    }
    Ok(Some(partial))
}

/// Stub Keel/Rex desktop APIs so a user's full `~/.config/keel/init.lua` runs
/// cleanly when `hux` loads it.
#[cfg(test)]
#[test]
fn desktop_plugin_declarations_do_not_break_agent_config() {
    eval_lua_config(r#"
        keel.agent { provider='auto' }
        keel.on('desktop.pane_focused', function() error('desktop only') end)
        keel.after(0,function() end):cancel()
        keel.rpc.handle('plugin.demo', function() end)
        keel.tab_menu.register('Demo','demo.show')
        keel.surface_picker.register{title='Demo',html='Hi'}
        keel.set('reload.watch', true)
        local rows = keel.surface_picker.defaults()
        rows[1].key = 'J'
        keel.surface_picker.configure(rows)
        keel.theme.define('ink',{})
        keel.program.register{key='test'}
        assert(keel.store('demo'):get('key',42)==42)
        local function desktop_only() error('desktop only') end
        assert(not keel.api.has('ui.register'))
        keel.plugin{name='example', setup=desktop_only}
        keel.group('example', desktop_only)
        keel.keymap.set('ctrl+g',desktop_only)()
        assert(#keel.keymap.list()==0)
        keel.opt.set('sidebar.width',320)
        keel.events.on('desktop.ready',desktop_only):cancel()
        keel.schedule(desktop_only):cancel()
        local remove, update = keel.ui.register{id='demo',slot='statusline.left'}
        update{text='demo'}; remove()
        keel.hooks.register('link.open',desktop_only)()
        keel.menu.register('pane',{id='demo',run=desktop_only})()
        keel.palette.register('demo',desktop_only)()
        keel.health.register('demo',desktop_only)()
        keel.chat.command{name='demo',run=desktop_only}()
        keel.chat.context{name='demo',resolve=desktop_only}()
        assert(#keel.agents.list()==0)
    "#, Path::new("init.lua")).unwrap();
}

fn install_desktop_stubs(lua: &Lua, api: &Table) -> mlua::Result<()> {
    let noop = lua.create_function(|_, _: mlua::MultiValue| Ok(()))?;
    for name in [
        "bind", "mode", "host", "action", "perform", "send", "notify", "invoke", "on", "exec_async",
    ] {
        api.set(name, noop.clone())?;
    }
    api.set(
        "unbind",
        lua.create_function(|_, _: mlua::MultiValue| Ok(0usize))?,
    )?;
    api.set(
        "bindings",
        lua.create_function(|lua, _: mlua::MultiValue| lua.create_table())?,
    )?;
    api.set(
        "modes",
        lua.create_function(|lua, _: mlua::MultiValue| lua.create_table())?,
    )?;
    api.set(
        "exec",
        lua.create_function(|lua, _: mlua::MultiValue| {
            let t = lua.create_table()?;
            t.set("ok", false)?;
            t.set("stdout", "")?;
            t.set("stderr", "")?;
            Ok(t)
        })?,
    )?;

    lua.load(r#"
        local api = ...
        local function noop() end
        api.after = function() return { cancel=noop, active=function() return false end } end
        api.every = api.after
        api.transient = function(_, _, initial) return initial or {} end
        api.store = function() return { get=function(_, _, default) return default end, set=noop } end
        api.on = function() return noop end
        api.exec_async = api.after
        api.call_async = api.after
        api.load_trusted = noop
        api.rpc = { handle=noop }
        api.tab_menu = { register=noop }
        api.program = { register=noop }
        api.surface_picker = { register=noop }
        api.surface = { open=noop, send=noop }
        api.chrome = { set=noop, tab=noop }
        api.theme = { define=noop }
    "#).call::<()>(api.clone())?;

    // The shared config may modify individual default rows before registering them.
    // Accept desktop config without depending on a sibling Keel checkout.
    lua.load(r#"
        local picker = ...
        picker.configure = function() end
        function picker.defaults()
            return {
                {id='terminal', title='Terminal', key='T'},
                {id='html', title='HTML Page', key='H', short='HTML'},
                {id='pr', title='Pull Request', key='P', short='PR'},
                {id='agent', title='Agent (Hux)', key='A', short='Agent'},
                {id='app', title='Linux App', key='L', short='App'},
            }
        end
    "#).call::<()>(api.get::<Table>("surface_picker")?)?;

    // rex.json.encode / decode
    let json_tbl = lua.create_table()?;
    json_tbl.set(
        "encode",
        lua.create_function(|lua, v: LuaValue| {
            let j: serde_json::Value = lua.from_value(v)?;
            serde_json::to_string(&j).map_err(mlua::Error::external)
        })?,
    )?;
    json_tbl.set(
        "decode",
        lua.create_function(|lua, s: String| {
            let j: serde_json::Value = serde_json::from_str(&s).map_err(mlua::Error::external)?;
            lua.to_value(&j)
        })?,
    )?;
    api.set("json", json_tbl)?;

    // rex.match.<kind>(opts?) -> { matcher = kind }
    let match_tbl = lua.create_table()?;
    let match_mt = lua.create_table()?;
    match_mt.set(
        "__index",
        lua.create_function(|lua, (_tbl, kind): (Table, String)| {
            lua.create_function(move |lua, _: mlua::MultiValue| {
                let out = lua.create_table()?;
                out.set("matcher", kind.clone())?;
                Ok(out)
            })
        })?,
    )?;
    match_tbl.set_metatable(Some(match_mt))?;
    api.set("match", match_tbl)?;

    // Forgiving no-op proxy table for rex.ui / rex.client / rex.session / etc.
    let proxy_mt = lua.create_table()?;
    proxy_mt.set(
        "__call",
        lua.create_function(|_, _: mlua::MultiValue| Ok(()))?,
    )?;
    let proxy_factory = lua.create_function(move |lua, (): ()| {
        let tbl = lua.create_table()?;
        let mt = lua.create_table()?;
        mt.set(
            "__call",
            lua.create_function(|_, _: mlua::MultiValue| Ok(()))?,
        )?;
        mt.set(
            "__index",
            lua.create_function(|lua, (_t, _k): (Table, LuaValue)| {
                let child = lua.create_table()?;
                let cmt = lua.create_table()?;
                cmt.set(
                    "__call",
                    lua.create_function(|_, _: mlua::MultiValue| Ok(()))?,
                )?;
                child.set_metatable(Some(cmt))?;
                Ok(child)
            })?,
        )?;
        tbl.set_metatable(Some(mt))?;
        Ok(tbl)
    })?;
    for sub in [
        "ui", "client", "session", "window", "block", "pane", "server", "layout",
    ] {
        let tbl: Table = proxy_factory.call(())?;
        api.set(sub, tbl)?;
    }
    let _ = proxy_mt;

    // Shared init.lua may declare desktop plugins. Keep their callbacks inert,
    // including on disposal, and never advertise desktop capabilities here.
    lua.load(r#"
        local k = ...
        local function noop() end
        local function cleanup() return noop end
        local function empty() return {} end
        k.api = { has=function() return false end, info=function() return {runtime='hux'} end }
        k.opt = { get=noop, inspect=empty, set=noop, reset=noop }
        k.keymap = { set=cleanup, delete=function() return 0 end, list=empty, inspect=empty }
        k.plugin, k.group, k.on_dispose = noop, noop, noop
        k.owned = function(fn) return fn end
        k.plugins = { activate=noop, dispose=noop, list=empty, get=noop }
        k.schedule, k.defer = k.after, k.after
        k.events = { on=k.after, emit=function() return false end, stats=empty }
        k.ui.register = function() return noop, noop end
        k.ui.inspect = empty
        k.hooks, k.menu, k.palette = {register=cleanup}, {register=cleanup}, {register=cleanup}
        k.health = { register=cleanup, run=function()
            return {ok=true,checks={},counts={ok=0,warn=0,error=0}}
        end }
        k.chat = { command=cleanup, context=cleanup }
        k.agents = { list=empty, current=noop, get=noop }
    "#).call::<()>(api.clone())?;

    Ok(())
}
