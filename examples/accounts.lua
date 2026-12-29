-- Standalone ~/.config/hux/init.lua. Merge these fields into an existing return table.
local root = assert(os.getenv("HOME")) .. "/.hux-accounts/"
local function claude(name)
  return {
    driver = "claude-stream-json", command = { "claude" },
    env = { CLAUDE_CONFIG_DIR = root .. name },
  }
end
local function codex(name)
  return {
    driver = "codex-app-server", command = { "codex", "app-server" },
    env = { CODEX_HOME = root .. name },
  }
end

return {
  provider = "claude_work", -- pinned; select auto explicitly to enable fallback
  providers = {
    claude_work = claude("claude-work"),
    claude_lab = claude("claude-lab"),
    codex_work = codex("codex-work"),
    codex_lab = codex("codex-lab"),
  },
  -- Only rank accounts authorized for the same prompts, files and history.
  ranking = {
    { provider = "claude_work" },
    { provider = "codex_work" },
  },
}
