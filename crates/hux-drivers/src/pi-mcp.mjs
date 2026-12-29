// Loaded by Hux with --extension for this Pi process only. No user/project
// configuration is written. Keep native MCP image blocks intact (no CLI wrapper).
export default function registerHuxMcp(pi) {
  // get_available_models and set_model both use Pi's in-memory snapshot.
  // Reload local configuration in the running session, never via a prompt.
  let stop;
  pi.on("session_start", async (_, ctx) => {
    stop?.();
    if (typeof ctx.modelRegistry?.refresh !== "function") return;
    const { watchFile, unwatchFile } = await import("node:fs");
    const { join } = await import("node:path");
    const { homedir } = await import("node:os");
    const file = join(process.env.PI_CODING_AGENT_DIR || join(homedir(), ".pi", "agent"), "models.json");
    let running = false, dirty = false, closed = false;
    const refresh = async () => {
      dirty = true;
      if (running || closed) return;
      running = true;
      try {
        while (dirty && !closed) {
          dirty = false;
          await ctx.modelRegistry.refresh({ allowNetwork: false, signal: AbortSignal.timeout(15000) });
        }
      } catch {
        // Retry on the next change or periodic refresh.
      } finally { running = false; }
    };
    watchFile(file, { persistent: false, interval: 2000 }, refresh);
    const timer = setInterval(refresh, 300000);
    timer.unref?.();
    stop = () => {
      closed = true;
      clearInterval(timer);
      unwatchFile(file, refresh);
    };
  });
  pi.on("session_shutdown", () => stop?.());
  const servers = HUX_MCP_SERVERS;
  if (!servers.length) return;
  if (typeof pi.registerMcpServer !== "function") {
    throw new Error("Hux MCP tools require Pi with registerMcpServer support (Pi 1.10+). Upgrade Pi; do not fall back to screenshot files.");
  }
  for (const server of servers) {
    const config = { command: server.command, args: server.args, env: server.env };
    if (server.name === "keel") {
      // Direct tools are ready before the first model request. The rest of
      // Keel (layout, input, sudo, system update) stays reachable from codemode
      // without inflating every prompt. Agent-to-agent tools are direct: a
      // parent on another harness will tell this agent to use them by name.
      config.description = "Keel panes and agents: message/fork/wait for agents, pane discovery, HTML previews, pane-owned private apps (inline screenshots, act in image pixels).";
      config.exposure = "codemode";
      config.toolExposure = {
        keel_message_agent: "direct",
        keel_fork_agent: "direct",
        keel_wait_pane: "direct",
        "keel_app_*": "direct",
        keel_list_panes: "direct",
        keel_inspect_pane: "direct",
        keel_read_pane: "direct",
        keel_screenshot_pane: "direct",
        keel_open_pane: "direct",
        keel_close_pane: "direct",
      };
      // Human handoffs can legitimately wait longer than Pi's default 60 s.
      config.timeout = 3660;
    }
    pi.registerMcpServer(server.name, config);
  }
}
