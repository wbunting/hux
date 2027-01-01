# Hux

**Different agents. Same terminal.** [usehux.dev](https://usehux.dev)

Hux (formerly Loomd) runs Claude Code, Codex, Pi, Antigravity, Gemini CLI, Grok Build and OpenCode through their structured protocols. Keep your existing CLI sign-ins. Use one terminal interface, stream events to a script, or expose one ACP server to an editor.

<p align="center">
  <a href="https://usehux.dev/blog/announcing-hux/#film"><img src="assets/hux.gif" width="560" alt="Hux uses a design skill to review a dark-mode change with Claude Code, then hands the conversation to Codex to fix the CSS."></a>
  <br>
  <a href="https://usehux.dev/blog/announcing-hux/">Announcing Hux</a> · <a href="https://usehux.dev/blog/announcing-hux/#film">Watch with sound (20s)</a> · <a href="#install">Install</a>
</p>

## Install

macOS or Linux (x64 and ARM64):

```sh
curl -fsSL https://usehux.dev/install | sh
```

Windows PowerShell (x64 and ARM64):

```powershell
irm https://usehux.dev/install.ps1 | iex
```

Or [download a prebuilt archive](https://github.com/wbunting/hux/releases). Sign in to a supported agent CLI and run `hux`. The Unix installer puts the binary in `~/.local/bin` by default. Windows uses `%LOCALAPPDATA%\Hux\bin`. Linux uses static musl builds by default; GNU builds are also available. The Herdr socket and instruction sync integrations require Unix.

## First run

Run `hux` in your project. A bare interactive launch with no existing config or session database opens setup. Run `hux setup` to revisit it. Explicit launches, scripts, and resumed sessions skip the wizard.

1. **Agents** — ↑/↓ selects a CLI. Enter previews an install or login command; **Y** runs it in your home directory. Hux checks Claude Code and Codex sign-in with their native status commands. For Pi, Gemini CLI, Grok Build, OpenCode and Antigravity, “Installed” means the binary was found, not that login works. Manage custom profiles in their own CLIs. Press **R** to recheck or **Tab** to continue with an installed agent.
2. **Defaults** — choose the agent, [tool approval](#tool-approval--auto-approve) transcript width, and chat mode with ←/→. **Standard** is the default. **Conversational** (experimental) shares context with a separate presenter for shorter replies. Check the displayed presenter is available and trusted; set `[conversation].presenter` in TOML to change it. Use `/details` for the full record. Hux uses the agent's configured model; use `/model` in chat to change it. Tab reviews your choices, Esc goes back.
3. **Review** — Enter saves a new `config.toml` and starts chat, or **S** saves and exits. If a global, legacy, explicit or project configuration exists, choices apply only to this launch. Esc from Agents exits without writing settings; completed installations and sign-ins remain.

## Build from source

Install Rust stable, a C compiler and at least one supported agent CLI. Sign in to the agent separately. From this checkout:

```sh
cargo install --locked --path crates/hux-cli --bin hux
hux providers
hux --provider claude --approval ask
grok login                         # once, for Grok Build
hux --provider grok --approval ask
hux run --provider codex --approval ask --format stream-json -p 'Review the diff'
hux acp --approval ask
```

**New installations default to `ask`.** Existing configuration overrides still apply, including `yolo`. Approval capabilities vary by provider. Only load project configs and extensions you trust.

## Upgrading from Loomd

Hux installs only `hux`. Update shell aliases and resume commands, rename `LOOMD_CONFIG` to `HUX_CONFIG`, and move project overrides to `.hux.toml` or `.hux.lua`. Hux reads the old session database if no Hux database exists. When neither global Hux config exists, it checks the old Loomd TOML and Keel Lua locations. Use `hux init` to start a new config.

## Architecture

- `crates/hux-core` — Lua (`~/.config/hux/init.lua`) and TOML configuration (`~/.config/hux/config.toml` + `.hux.toml`), canonical `RuntimeEvent` schema, `ProviderDriver` / `DriverSession` traits, SQLite `SessionStore`, cross-provider `/handoff` synthesis, and native Herdr Unix-socket pane reporting (`herdr`).
- `crates/hux-pi-compat` — Four-tier Pi compatibility layer: pure-Rust discovery of `~/.pi/agent/` packages, Agent Skills (`SKILL.md`), Markdown prompt templates (`prompts/*.md`), and JSON themes (`themes/*.json`); static `.ts`/`.js` extension classifier (`portable` / `partial` / `pi-only` / `disabled`); optional Node/Bun sidecar host for portable TypeScript Pi extensions; and a local stdio MCP proxy (`hux mcp-bridge`) exposing `pi.registerTool(...)` to non-Pi harnesses.
- `crates/hux-drivers` — Four native protocol drivers:
  - `acp`: Agent Client Protocol JSON-RPC 2.0 (`agy acp`, `gemini --acp`, `grok agent stdio`, `opencode acp`, `hux acp`, …)
  - `pi-rpc`: Pi JSONL RPC (`pi --mode rpc`)
  - `claude-stream-json`: Claude Code bidirectional `stream-json` + control approvals
  - `codex-app-server`: Codex CLI `app-server` stdio JSON-RPC
- `crates/hux-acp-server` — Full ACP JSON-RPC 2.0 server (`initialize`, `session/new`, `session/load`, `session/list`, `session/close`, `session/prompt`, `session/cancel`, `session/set_mode`, `session/set_config_option`, `session/update`, bidirectional `session/request_permission`).
- `crates/hux-tui` — Ratatui TUI frontend.
- `crates/hux-cli` — the `hux` executable.

## Tool approval / auto-approve

By default, Hux uses `ask` and forwards that
policy to every wrapped provider. Open `/settings` → **Tool approval** and press
Space/Enter to cycle the running session’s policy, or type `/approval ask` (or
`auto-edit`, `yolo`, `plan`) to change it live. Changes are session-local; set
the startup default in `~/.config/hux/config.toml` (or the project’s `.hux.toml`)
to keep a stricter default across launches:

```toml
[defaults]
approval = "ask" # yolo | auto-edit | ask | plan
```

For one launch, use `hux --approval ask` (or `yolo`, `auto-edit`, `plan`); headless
mode also accepts `hux run --yolo -p "your task"` or `hux run --approval ask -p "..."`.

| Policy | Behavior |
| --- | --- |
| `yolo` | Auto-approve all tool permission requests. **Only use with trusted tasks and workspaces.** |
| `auto-edit` | Auto-approve reads and file edits where supported; still ask for shell execution. |
| `ask` | Auto-allow read-only tools where classified; prompt for edits and shell execution from the wrapped CLI. |
| `plan` | Request native planning/read-only behavior where supported; allow read-only tools and deny mutating/shell permission requests. |

Hux forwards the policy rather than just changing the UI:

- **Codex:** `approvalPolicy` + sandbox on thread start/resume; live changes also
  send `approvalPolicy` + `sandboxPolicy` on the next turn. `yolo` uses `never` +
  `danger-full-access` (**disables the Codex sandbox**); switching back restores
  workspace-write/read-only on the next turn. Permission-request handling updates immediately,
  but changing modes does not revoke operations already running.
- **Claude:** `--permission-mode` at startup and `set_permission_mode` over the
  live control channel (`default`, `acceptEdits`, `bypassPermissions`, `plan`), plus
  client-boundary handling on `can_use_tool`.
- **ACP (`agy`, `gemini`, `grok`, `opencode`, …):** forwards compatible `approval` config
  options, maps native permission/plan mode selectors (such as Antigravity's
  `default`/`accept-edits`/`auto`/`plan` and OpenCode's `build`/`plan`) via
  `session/set_config_option` or `session/set_mode`, and enforces the policy at the
  client boundary on `session/request_permission` (auto-allowing read-only
  `read`/`search`/`think` calls in `ask` and `plan`, and normalizing `toolCall.kind`
  when re-forwarding permissions over `hux acp`).
- **Pi:** Pi has no native permission-mode RPC; applies to extension confirmation
  requests only. This does not add a sandbox or tool gate to Pi’s built-in tools.

The same live setting is exposed to ACP clients through
`session/set_config_option` with `configId = "approval"`. Ranked failover carries
the selected policy to subsequent providers. Pending prompts still need an answer;
changing the policy affects future permission requests. These policies cannot make
a provider read-only if it offers neither a native restriction nor permission requests.

## Multiple signed-in accounts

`providers` is a patch, not an inventory. OpenCode is just the example in
`hux init`. Hux already defines **agy, claude, codex, gemini, grok, opencode, pi**.
Run `hux providers` to see enabled names and binary availability (not login status).
A new name needs both a driver and a command. Use one stable name per account:
[examples/accounts.lua](examples/accounts.lua) is a standalone `~/.config/hux/init.lua`
return table with two Claude and two Codex profiles. Merge its fields into your
existing table; keep other overrides. Paths in `env` are literal, not shell-expanded.

**Sign in yourself** with current, unmodified CLIs. Start in a clean shell without
API key, gateway or cloud overrides. On Unix, for example:

```sh
root="$HOME/.hux-accounts"
(umask 077; mkdir -p "$root/claude-work" "$root/claude-lab" "$root/codex-work" "$root/codex-lab")
CLAUDE_CONFIG_DIR="$root/claude-work" claude auth login
CLAUDE_CONFIG_DIR="$root/claude-work" claude auth status
CODEX_HOME="$root/codex-work" codex login
CODEX_HOME="$root/codex-work" codex login status
# Repeat with -lab instead of -work. Verify each identity in the CLI (/status).
```

* [Claude Code](https://code.claude.com/docs/en/authentication#log-in-with-multiple-accounts)
  separates claude.ai logins, settings and history by directory. Current macOS
  Keychain entries are directory-specific; Linux, Windows and macOS fallback use
  files. **Keyless Console profiles are separate from this mechanism.** Check
  settings, credential helpers and federation before relying on a directory.
* [Codex](https://developers.openai.com/codex/auth/) uses its home for state and
  configuration. For explicit file isolation, if permitted, set
  `cli_auth_credentials_store = "file"` at the top level of each home's `config.toml`
  **before** login. This puts sensitive plaintext `auth.json` there; protect it
  with private permissions/ACLs. Keyring/auto depend on OS, backend and version;
  don't assume separation. Respect managed settings. A Codex configuration
  profile (`--profile`) isn't a separate login.
* Never put tokens in Lua, commands or logs. Hux sets env per child, not globally.
  Explicit Claude directories suppress inherited Anthropic API/auth tokens,
  Claude OAuth token, named profile, federation rule and Bedrock/Vertex/Foundry
  switches; explicit Codex homes suppress inherited OpenAI and Codex API keys.
  Explicit provider env wins. This is **not a sandbox**: other settings, tools,
  project overrides and filesystem access still apply. Hux displays the alias,
  not a verified account. Never repoint it or change its login to another user;
  assign a new alias and start a new session instead.

Select `hux --provider claude_lab` or `/handoff codex_lab`. Handoff starts a fresh
native session but shares transcript context; use a new Hux session for privacy.
The example pins `claude_work`; only `--provider auto` or `/handoff auto` uses its
ranking. To rank the same model twice, use two distinct aliases with the same
`model`. Only rank accounts permitted to receive the same data. Review separate
autotitle and presenter targets too. Other CLIs can use the same alias pattern
with their documented home selector and driver; prefer pinned selection as the
special protections below only activate for these two directory variables.

Use your own authorized accounts only. Follow [Anthropic's terms](https://code.claude.com/docs/en/legal-and-compliance),
[OpenAI's terms](https://openai.com/policies/terms-of-use/) and organization rules.
Don't pool subscriptions, proxy credentials, evade limits or bypass access controls.
Native sign-in isn't permission to offer subscription access to other users.

## Ranked provider/model failover

Set a ranking in `~/.config/hux/config.toml` (or replace the whole list in `.hux.toml`):

```toml
[defaults]
provider = "auto"
ranking = [
  { provider = "agy" },
  { provider = "pi", model = "vendor/model-id" }, # replace with your exact model ID
  { provider = "claude" },
]
```

You can also keep a pinned default and select `--provider auto`, `/handoff auto`, or the **Auto (ranked)** ACP provider mode. A named provider never falls back. Each entry uses its own `model`, then `[providers.NAME].model`, then that CLI’s default; `--model` and `[defaults].model` do not override the ranking. The same provider can appear with different models or effort levels. For Pi and ACP providers exposing `thought_level` (such as Antigravity), add `effort = "medium"` or `effort = "high"` to an entry. Hux checks that the provider accepted the setting before sending the prompt.

**Account-safe ranking:** if any ranked provider explicitly sets `CLAUDE_CONFIG_DIR`
or `CODEX_HOME`, the whole chain only skips missing executables or startup
timeouts and retries settled error turns with an exact outage message
(`overloaded`, `service unavailable`, `503 Service Unavailable`, `502 Bad Gateway`,
`504 Gateway Timeout`, ignoring case) before reported activity. No automatic
replay after tool calls, approvals, partial output, ambiguous disconnects,
quota/auth errors or failed background wakes. Check effects before manually
retrying: Hux only knows what the CLI reports.

For other rankings, Auto skips candidates that fail to start and continues an interrupted request on a blocking quota, recognized availability error, or disconnected process. The replacement gets the original request and a bounded transcript of recent conversation, partial output, and reported tool activity. This is a context handoff, **not a rollback**: work already performed remains in the workspace. Only list providers you trust with this context. An informational limit warning, cancellation, refusal, or ordinary request error does not advance the chain.

The selected candidate stays active across turns. A turn never loops back to a failed candidate; exhaustion ends the turn with an error. A new request after exhaustion, or reloading a saved auto session, starts from the top. Reload first tries the matching alias and model’s native session; fresh children receive transcript context, never another alias’s native ID. Auto supports declarative Pi resources; portable TypeScript extension sidecars require a pinned provider.

## Herdr Integration

When `hux` runs interactively inside a [Herdr](https://herdr.dev) terminal pane (`HERDR_ENV=1`, `HERDR_SOCKET_PATH`, and `HERDR_PANE_ID`), it automatically activates native pane-state reporting over Herdr's Unix domain socket (and is a zero-cost no-op outside Herdr):

- **Lifecycle states (`pane.report_agent`)**:
  - `idle` on startup and whenever a turn completes (`TurnCompleted`)
  - `working` when a prompt starts or resumes after answering an approval prompt
  - `blocked` when `ApprovalRequested` opens or on fatal / blocking rate-limit errors
- **Session tracking & restart restore (`pane.report_agent_session`)**:
  - Reports the `hux` SQLite session ID and `resume_argv = ["hux", "--resume", "<session_id>"]` on startup, `/resume`, `/provider`, `/handoff`, and `/clear`.
  - Install `hux` on your `PATH` (e.g. `cargo install --path crates/hux-cli`) so Herdr's `session.resume_agents_on_restore` can relaunch `hux --resume <id>` after server restarts.
- **Provider/model sidebar metadata (`pane.report_metadata`)**:
  - Updates `display_agent` (e.g. `hux (pi)`) plus `$provider` / `$model` pane tokens live across `/provider`, `/handoff`, `/model`, and `/resume`.
- **Clean handoff & exit (`pane.release_agent`)**:
  - Releases pane authority cleanly on TUI exit.
- **Child-process isolation**:
  - Scrubs inherited `HERDR_*` variables from wrapped CLI subprocesses (`pi`, `claude`, `codex`, `opencode`, …) so their own Herdr hooks/plugins cannot fight `hux` for the same pane.

### Useful commands

```bash
# Check whether hux sees an active Herdr pane and reachable socket
hux herdr status

# Print an optional ~/.config/herdr/config.toml [[keys.command]] launcher snippet
hux herdr config-snippet
```

## Pi Extension & Resource Compatibility

Hux automatically discovers your `~/.pi/agent/` resources (and `~/.agents/skills`) and bridges what can run safely across every wrapped CLI (`claude`, `codex`, `agy`, `gemini`, `grok`, `opencode`, and `pi`):

1. **Declarative Pi Resources (Pure Rust, all harnesses)**:
   - **Agent Skills (`SKILL.md`)** — Advertised via `<available_skills>` (`--append-system-prompt` on Claude; initial context preamble on Codex & ACP) and invocable explicitly on any provider via `/skill:<name> [args]`.
   - **Prompt Templates (`prompts/*.md`)** — Expanded directly by Hux with full Pi argument substitution (`$1`, `$@`, `$ARGUMENTS`, `${1:-default}`, `${@:-default}`, `${@:N}`, `${@:N:L}`).
   - **Themes (`themes/*.json`)** — Loaded directly in `hux-tui` (hex, ANSI 256, OKLCH, OKHSL, and `vars` chains). Defaults to `"auto"` (follows `~/.pi/agent/settings.json`); switch live with `/theme [name]`.
2. **Full Pi RPC Extension UI (`provider = "pi"`)**:
   - Handles `notify`, `setStatus`, `setWidget`, `setTitle`, `set_editor_text`, and interactive `select` / `confirm` / `input` / `editor` modals, plus `get_commands` passthrough for native Pi extension slash commands.
3. **Portable TypeScript Extensions & Local MCP Tool Bridge (non-Pi harnesses)**:
   - Hux also forwards enabled servers from the Pi agent directory’s `mcp.json` to Claude, Codex and ACP sessions, including ranked sessions, even when the TS bridge is off. Pi loads its own file. Set `pi_compat.mcp_tool_bridge = false` to disable file forwarding. Only trusted projects (`trust_project_pi = true`) can add servers or override user entries via `.pi/mcp.json`. Client, Keel and extension registrations take precedence over file entries with the same name.
   - Supports stdio commands, arguments and env, plus streamable HTTP URLs and headers where supported. Environment references like `${TOKEN}` are expanded. Pi-only authentication, shell substitutions, custom server working directories and hidden-tool restrictions aren’t portable; those entries are skipped. Other Pi tool discovery preferences are handled by the receiving CLI.
   - Static classifier labels discovered `.ts`/`.js` extensions as `portable`, `partial`, `pi-only`, or `disabled` (skipping Pi-internal loop/HTTP/compaction hooks on non-Pi harnesses, and never double-loading on `provider = "pi"`).
   - Portable extensions (`registerCommand`, `before_agent_start`, `input`, observational lifecycle hooks, `ctx.ui.*`, `pi.exec`, `sendUserMessage`) run in a lightweight Node/Bun sidecar.
   - `pi.registerTool(...)` tools are exposed over a local stdio MCP server (`hux mcp-bridge`) injected into Claude (`--mcp-config`), Codex (`-c mcp_servers.*`), and ACP (`session/new.mcpServers`).

```bash
# Inspect discovered Pi packages, skills, prompts, themes, and extension compatibility tiers
hux extensions
hux extensions --json
```

## Release and compatibility

Run `cargo test --locked --workspace`. The release workflow builds and smoke-tests each target before publishing version tags. Archives include the binary, README, example configuration and license. Verify the accompanying SHA-256 checksum before installation.

## License

Hux is licensed under [MIT](LICENSE). Earlier Loomd releases remain available under their original GPL-3.0-or-later terms. The site includes [IBM Plex Mono](site/LICENSE-font) and [LobeHub icons](site/LICENSE-icons) under their respective licenses. Third-party marks belong to their owners.
