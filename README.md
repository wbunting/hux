# Hux

**Different agents. Same terminal.** [usehux.dev](https://usehux.dev)

Hux (formerly Loomd) runs Claude Code, Codex, Pi, Antigravity, Gemini CLI and OpenCode through their structured protocols. Keep your existing CLI sign-ins. Use one terminal interface, stream events to a script, or expose one ACP server to an editor.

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

## Build from source

Install Rust stable, a C compiler and at least one supported agent CLI. Sign in to the agent separately. From this checkout:

```sh
cargo install --locked --path crates/hux-cli --bin hux
hux providers
hux --provider claude --approval ask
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
  - `acp`: Agent Client Protocol JSON-RPC 2.0 (`agy acp`, `gemini --acp`, `opencode acp`, `hux acp`, …)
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
- **ACP (`agy`, `gemini`, `opencode`, …):** forwards compatible `approval` config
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

Auto skips candidates that fail to start and continues an interrupted request on a blocking quota, recognized availability error, or disconnected process. The replacement gets the original request and a bounded transcript of recent conversation, partial output, and reported tool activity. This is a context handoff, **not a rollback**: work already performed remains in the workspace. Only list providers you trust with this context. An informational limit warning, cancellation, refusal, or ordinary request error does not advance the chain.

The selected candidate stays active across turns. A turn never loops back to a failed candidate; exhaustion ends the turn with an error. A new request after exhaustion, or reloading a saved auto session, starts from the top. Reload uses Hux’s saved transcript, not another CLI’s native session ID. Auto supports declarative Pi resources; portable TypeScript extension sidecars require a pinned provider.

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

Hux automatically discovers your `~/.pi/agent/` resources (and `~/.agents/skills`) and bridges what can run safely across every wrapped CLI (`claude`, `codex`, `agy`, `gemini`, `opencode`, and `pi`):

1. **Declarative Pi Resources (Pure Rust, all harnesses)**:
   - **Agent Skills (`SKILL.md`)** — Advertised via `<available_skills>` (`--append-system-prompt` on Claude; initial context preamble on Codex & ACP) and invocable explicitly on any provider via `/skill:<name> [args]`.
   - **Prompt Templates (`prompts/*.md`)** — Expanded directly by Hux with full Pi argument substitution (`$1`, `$@`, `$ARGUMENTS`, `${1:-default}`, `${@:-default}`, `${@:N}`, `${@:N:L}`).
   - **Themes (`themes/*.json`)** — Loaded directly in `hux-tui` (hex, ANSI 256, OKLCH, OKHSL, and `vars` chains). Defaults to `"auto"` (follows `~/.pi/agent/settings.json`); switch live with `/theme [name]`.
2. **Full Pi RPC Extension UI (`provider = "pi"`)**:
   - Handles `notify`, `setStatus`, `setWidget`, `setTitle`, `set_editor_text`, and interactive `select` / `confirm` / `input` / `editor` modals, plus `get_commands` passthrough for native Pi extension slash commands.
3. **Portable TypeScript Extensions & Local MCP Tool Bridge (non-Pi harnesses)**:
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
