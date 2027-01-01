//! Local onboarding runs before any driver or session is started.
use anyhow::{Context, Result, ensure};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use hux_core::{ApprovalMode, Config};
use hux_drivers::check_providers_health;
use ratatui::{
    prelude::*,
    widgets::{Paragraph, Wrap},
};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub fn unconfigured(explicit: Option<&Path>, cwd: &Path) -> bool {
    explicit.is_none()
        && !Config::has_global_config()
        && ![".hux.toml", ".hux.lua", ".keel.lua"]
            .iter()
            .any(|p| cwd.join(p).exists())
}

struct Agent {
    id: &'static str,
    label: &'static str,
    install: &'static str,
    login: &'static [&'static str],
    hint: &'static str,
}

const AGENTS: [Agent; 7] = [
    Agent {
        id: "claude",
        label: "Claude Code",
        install: if cfg!(windows) {
            "irm https://claude.ai/install.ps1 | iex"
        } else {
            "curl -fsSL https://claude.ai/install.sh | bash"
        },
        login: &["auth", "login"],
        hint: "Use your Claude account or configured API access.",
    },
    Agent {
        id: "codex",
        label: "Codex",
        install: if cfg!(windows) {
            "irm https://chatgpt.com/codex/install.ps1 | iex"
        } else {
            "curl -fsSL https://chatgpt.com/codex/install.sh | sh"
        },
        login: &["login"],
        hint: "Sign in with ChatGPT or use your configured API access.",
    },
    Agent {
        id: "pi",
        label: "Pi",
        install: "npm install -g @earendil-works/pi-coding-agent",
        login: &[],
        hint: "Run /login inside Pi, then /quit to return here.",
    },
    Agent {
        id: "gemini",
        label: "Gemini CLI",
        install: "npm install -g @google/gemini-cli",
        login: &[],
        hint: "Choose /auth inside Gemini, then /quit to return here.",
    },
    Agent {
        id: "grok",
        label: "Grok Build",
        install: if cfg!(windows) {
            "irm https://grok.com/product/build/install.ps1 | iex"
        } else {
            "curl -fsSL https://grok.com/product/build/install.sh | bash"
        },
        login: &["login"],
        hint: "Sign in with your Grok account.",
    },
    Agent {
        id: "opencode",
        label: "OpenCode",
        install: "npm install -g opencode-ai",
        login: &["auth", "login"],
        hint: "Choose a model provider in OpenCode's sign-in menu.",
    },
    Agent {
        id: "agy",
        label: "Antigravity",
        install: if cfg!(windows) {
            "irm https://antigravity.google/cli/install.ps1 | iex"
        } else {
            "curl -fsSL https://antigravity.google/cli/install.sh | bash"
        },
        login: &["login"],
        hint: "Follow the Google sign-in flow in Antigravity.",
    },
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Missing,
    Installed,
    SignedIn,
    SignIn,
    Custom,
    Disabled,
}
impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Missing => "Not installed    Install",
            Self::Installed => "Installed        Login not checked",
            Self::SignedIn => "Signed in        Manage login",
            Self::SignIn => "Needs sign-in    Sign in",
            Self::Custom => "Custom config    Manage in native CLI",
            Self::Disabled => "Disabled         Enable in config",
        }
    }
    fn selectable(self) -> bool {
        matches!(self, Self::Installed | Self::SignedIn | Self::SignIn)
    }
}

fn auth_state(id: &str, output: &std::process::Output) -> Status {
    if id == "claude" {
        let data = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok();
        match data.as_ref().and_then(|v| v.get("loggedIn")?.as_bool()) {
            Some(true) if output.status.success() => return Status::SignedIn,
            Some(false) => return Status::SignIn,
            _ => (),
        }
    } else if id == "codex" {
        for bytes in [&output.stdout, &output.stderr] {
            let msg = String::from_utf8_lossy(bytes).trim().to_ascii_lowercase();
            if msg.starts_with("not logged in") {
                return Status::SignIn;
            }
            if output.status.success() && msg.starts_with("logged in") {
                return Status::SignedIn;
            }
        }
    }
    Status::Installed
}

async fn scan(config: &Config, home: &Path) -> Vec<Status> {
    let health = check_providers_health(config);
    let builtin = Config::default();
    futures::future::join_all(AGENTS.iter().map(|agent| async {
        let id = agent.id;
        let Some(item) = health.iter().find(|p| p.name == id) else {
            return Status::Disabled;
        };
        let cfg = &config.providers[id];
        // Never probe an alias with the wrong credentials or execute a project-supplied command.
        if !cfg.env.is_empty()
            || cfg.command != builtin.providers[id].command
            || cfg.driver != builtin.providers[id].driver
        {
            return Status::Custom;
        }
        let Some(path) = &item.resolved_path else {
            return Status::Missing;
        };
        let args = match id {
            "claude" => ["auth", "status"],
            "codex" => ["login", "status"],
            _ => return Status::Installed,
        };
        let mut cmd = Command::new(path);
        cmd.current_dir(home)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
            Ok(Ok(out)) => auth_state(id, &out),
            _ => Status::Installed,
        }
    }))
    .await
}

const POLICIES: [(ApprovalMode, &str); 4] = [
    (
        ApprovalMode::Ask,
        "Ask before edits and shell commands where supported. Recommended.",
    ),
    (
        ApprovalMode::Plan,
        "Request read-only planning; deny edit and shell requests.",
    ),
    (
        ApprovalMode::AutoEdit,
        "Allow edits automatically; still ask before shell commands.",
    ),
    (
        ApprovalMode::Yolo,
        "Approve everything. Disables the Codex sandbox. Trusted work only!",
    ),
];

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Agents,
    Defaults,
    Review,
    Confirm,
}
struct Wizard {
    page: Page,
    row: usize,
    statuses: Vec<Status>,
    choices: Vec<String>,
    selected: usize,
    policy: usize,
    zen: bool,
    conversational: bool,
    presenter: String,
    fresh: bool,
    message: String,
}

impl Wizard {
    fn refresh(&mut self, config: &Config, statuses: Vec<Status>) {
        let previous = self.choices.get(self.selected);
        let mut choices: Vec<_> = AGENTS
            .iter()
            .zip(&statuses)
            .filter(|(_, s)| s.selectable())
            .map(|(a, _)| a.id.to_owned())
            .collect();
        if !self.fresh && !choices.contains(&config.defaults.provider) {
            choices.push(config.defaults.provider.clone());
        }
        let best = [Status::SignedIn, Status::Installed]
            .into_iter()
            .find_map(|status| statuses.iter().position(|s| *s == status))
            .map(|i| AGENTS[i].id);
        let preferred = previous.map(String::as_str).or({
            if self.fresh {
                best
            } else {
                Some(config.defaults.provider.as_str())
            }
        });
        self.selected = choices
            .iter()
            .position(|id| Some(id.as_str()) == preferred)
            .unwrap_or(0);
        self.choices = choices;
        self.statuses = statuses;
    }

    fn action(&self) -> String {
        let agent = &AGENTS[self.row];
        if self.statuses[self.row] == Status::Missing {
            agent.install.to_owned()
        } else {
            format!("{} {}", agent.id, agent.login.join(" "))
                .trim()
                .to_owned()
        }
    }

    fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let width = area.width.min(78);
        let area = Rect::new(
            (area.width - width) / 2,
            area.height.saturating_sub(22) / 2,
            width,
            area.height.min(22),
        );
        let mut lines = vec![
            Line::from("HUX   /   Welcome").cyan().bold(),
            Line::default(),
        ];
        let mut steps = Line::default();
        for (n, (page, label)) in [
            (Page::Agents, "Agents"),
            (Page::Defaults, "Defaults"),
            (Page::Review, "Review"),
        ]
        .iter()
        .enumerate()
        {
            let span = Span::raw(format!(" {} {}  ", n + 1, label));
            steps.push_span(
                if self.page == *page || (*page == Page::Agents && self.page == Page::Confirm) {
                    span.black().on_cyan().bold()
                } else {
                    span
                },
            );
        }
        lines.extend([steps, Line::default()]);
        let item = |i, text: String| {
            if self.page != Page::Review && self.row == i {
                Line::from(format!(" › {text}")).cyan().bold()
            } else {
                Line::from(format!("   {text}"))
            }
        };
        let footer = match self.page {
            Page::Agents => {
                lines.push("Connect any agents you use. Hux reuses their own sign-ins.".into());
                lines.push(Line::default());
                for (i, (agent, status)) in AGENTS.iter().zip(&self.statuses).enumerate() {
                    lines.push(item(i, format!("{:<15} {}", agent.label, status.label())));
                }
                lines.push(Line::default());
                lines.push(AGENTS[self.row].hint.into());
                lines.push("Installed alone does not verify login. You can skip sign-in.".into());
                "↑↓ Select   Enter Manage   R Recheck   Tab Continue   Esc Exit"
            }
            Page::Confirm => {
                lines.push(Line::from(AGENTS[self.row].label).bold());
                lines.push("Run this command in your home directory?".into());
                lines.push(Line::default());
                lines.push(Line::from(self.action()).yellow());
                lines.push(Line::default());
                lines.push(
                    if self.statuses[self.row] == Status::Missing {
                        "This installs software on your computer. Check the source first."
                    } else {
                        AGENTS[self.row].hint
                    }
                    .into(),
                );
                "Y Run command   Esc Cancel"
            }
            Page::Defaults | Page::Review => {
                let id = &self.choices[self.selected];
                let (mode, help) = POLICIES[self.policy];
                for (i, (name, value)) in [
                    ("Agent", id.as_str()),
                    ("Tool approval", mode.as_str()),
                    (
                        "Transcript",
                        if self.zen { "Centered" } else { "Full width" },
                    ),
                    (
                        "Chat mode",
                        if self.conversational {
                            "Conversational"
                        } else {
                            "Standard"
                        },
                    ),
                ]
                .iter()
                .enumerate()
                {
                    lines.push(item(i, format!("{name:<18} {value}")));
                }
                lines.push(Line::default());
                if self.page == Page::Defaults {
                    lines.push(match self.row {
                        0 => "Start with this agent and its configured model. Change with /model.",
                        1 => help,
                        2 => "Centered limits line length on wide terminals. Full width uses all columns.",
                        _ => "Standard shows full output. Conversational summarizes it (/details for full output).",
                    }.into());
                } else {
                    lines.push(help.into());
                    lines.push("/model selects a model · /settings adjusts this session".into());
                    lines.push(
                        "/handoff shares context with another agent. Use only trusted accounts."
                            .into(),
                    );
                }
                if self.conversational {
                    lines.push(
                        Line::from(format!(
                            "Experimental · shares context with presenter: {}",
                            self.presenter
                        ))
                        .yellow(),
                    );
                }
                if id == "pi" {
                    lines.push(
                        Line::from("Pi's built-in tools are not gated by this policy.").yellow(),
                    );
                }
                if AGENTS
                    .iter()
                    .position(|a| a.id == id)
                    .is_some_and(|i| self.statuses[i] == Status::SignIn)
                {
                    lines.push(
                        Line::from("Not signed in. Go back to Agents to sign in first.").yellow(),
                    );
                }
                lines.push(Line::default());
                lines.push(if self.fresh {
                    Line::from(format!(
                        "New defaults: {}",
                        Config::default_config_path().display()
                    ))
                } else {
                    Line::from("Session only · existing configuration will not be changed.")
                });
                if self.page == Page::Defaults {
                    "↑↓ Select   ←→ Change   Tab Review   Esc Back"
                } else if self.fresh {
                    "Enter Save & start   S Save & exit   Esc Back"
                } else {
                    "Enter Start   Esc Back"
                }
            }
        };
        let [body, notice, keys] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(2),
            Constraint::Length(2),
        ])
        .areas(area);
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
        frame.render_widget(
            Paragraph::new(self.message.as_str())
                .yellow()
                .wrap(Wrap { trim: false }),
            notice,
        );
        frame.render_widget(
            Paragraph::new(footer).cyan().wrap(Wrap { trim: false }),
            keys,
        );
    }
}

fn save(path: &Path, config: &Config) -> Result<()> {
    let content = format!(
        "# Hux startup defaults. Run hux setup to check logins.\n[defaults]\nprovider = {:?}\napproval = \"{}\"\n\n[tui]\nzen_mode = {}\n\n[conversation]\nenabled = {}\n",
        config.defaults.provider,
        config.defaults.approval,
        config.tui.zen_mode,
        config.conversation.enabled
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file =
        fs::File::create_new(path).with_context(|| format!("Cannot create {}", path.display()))?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

pub async fn run(config: &mut Config, fresh: bool) -> Result<bool> {
    ensure!(interactive(), "hux setup requires an interactive terminal");
    let home = dirs::home_dir().context("Cannot locate your home directory")?;
    let mut wizard = Wizard {
        page: Page::Agents,
        row: 0,
        statuses: vec![],
        choices: vec![],
        selected: 0,
        policy: POLICIES
            .iter()
            .position(|(m, _)| *m == config.defaults.approval)
            .unwrap_or(0),
        zen: config.tui.zen_mode,
        conversational: config.conversation.enabled,
        presenter: config.conversation.presenter.clone(),
        fresh,
        message: String::new(),
    };
    loop {
        // Ratatui installs a new panic hook per init. Remove it before returning
        // the terminal to a native CLI or the main chat (including on refresh).
        let previous_hook = std::panic::take_hook();
        let terminal = ratatui::try_init();
        let result = async {
            let mut terminal = terminal?;
            terminal.draw(|f| {
                f.render_widget(
                    Paragraph::new("Hux · Checking local agents and sign-ins…").cyan(),
                    f.area(),
                );
            })?;
            wizard.refresh(config, scan(config, &home).await);
            wizard.navigate(&mut terminal)
        }
        .await;
        let restored = ratatui::try_restore();
        std::panic::set_hook(previous_hook);
        restored?;
        match result? {
            Action::Exit => return Ok(false),
            Action::Finish(start) => {
                let provider = &wizard.choices[wizard.selected];
                if *provider != config.defaults.provider {
                    config.defaults.model = None;
                }
                config.defaults.provider.clone_from(provider);
                config.defaults.approval = POLICIES[wizard.policy].0;
                config.tui.zen_mode = wizard.zen;
                config.conversation.enabled = wizard.conversational;
                if fresh {
                    ensure!(
                        !Config::has_global_config(),
                        "A config appeared during setup. Run hux setup again."
                    );
                    save(&Config::default_config_path(), config)?;
                }
                return Ok(start);
            }
            Action::Refresh => (),
            Action::Run => {
                let agent = &AGENTS[wizard.row];
                let installing = wizard.statuses[wizard.row] == Status::Missing;
                let mut cmd = if installing {
                    // Only static vendor commands ever enter a shell.
                    let mut cmd = Command::new(if cfg!(windows) {
                        "powershell.exe"
                    } else {
                        "sh"
                    });
                    if cfg!(windows) {
                        cmd.args(["-NoProfile", "-Command"]);
                    } else {
                        cmd.arg("-c");
                    }
                    cmd.arg(agent.install);
                    cmd
                } else {
                    let mut cmd = Command::new(agent.id);
                    cmd.args(agent.login);
                    cmd
                };
                wizard.message = match cmd.current_dir(&home).status().await {
                    Ok(status) if status.success() && installing => {
                        "If still missing, reload your shell's PATH and run hux setup again.".into()
                    }
                    Ok(status) if status.success() => {
                        "Returned from native CLI. Rechecked available sign-in status.".into()
                    }
                    _ => "Command failed or cancelled. Check the native CLI and retry.".into(),
                };
                wizard.page = Page::Agents;
            }
        }
    }
}

enum Action {
    Exit,
    Refresh,
    Run,
    Finish(bool),
}
impl Wizard {
    fn navigate(&mut self, terminal: &mut ratatui::DefaultTerminal) -> io::Result<Action> {
        use KeyCode::{BackTab, Char, Down, Enter, Esc, Left, Right, Tab, Up};
        loop {
            let mut too_small = false;
            terminal.draw(|f| {
                too_small = f.area().width < 62 || f.area().height < 21;
                if too_small {
                    f.render_widget(
                        Paragraph::new("Resize to 62 × 21 for setup, or Esc to exit.")
                            .wrap(Wrap { trim: true }),
                        f.area(),
                    );
                } else {
                    self.render(f);
                }
            })?;
            let Event::Key(k) = event::read()? else {
                continue;
            };
            if k.kind != KeyEventKind::Press {
                continue;
            }
            self.message.clear();
            let rows = if self.page == Page::Agents {
                AGENTS.len()
            } else {
                4
            };
            if too_small {
                if matches!(k.code, Esc | Char('q' | 'c')) {
                    return Ok(Action::Exit);
                }
                continue;
            }
            match (self.page, k.code) {
                (_, Char('c')) if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(Action::Exit);
                }
                (Page::Agents, Esc | Char('q')) => return Ok(Action::Exit),
                (Page::Agents, Char('r' | 'R')) => return Ok(Action::Refresh),
                (Page::Agents, Enter) => {
                    if !matches!(self.statuses[self.row], Status::Custom | Status::Disabled) {
                        self.page = Page::Confirm;
                    }
                }
                (Page::Confirm, Char('y' | 'Y')) => return Ok(Action::Run),
                (Page::Confirm, Esc | BackTab | Char('n')) => self.page = Page::Agents,
                (Page::Agents, Tab | Right) => {
                    if self.choices.is_empty() {
                        self.message =
                            "Install an agent to start, or Esc to exit without saving.".into();
                    } else {
                        self.page = Page::Defaults;
                        self.row = 0;
                    }
                }
                (Page::Defaults, Esc | BackTab) => {
                    self.page = Page::Agents;
                    self.row = 0;
                }
                (Page::Defaults, Tab | Enter) => {
                    self.page = Page::Review;
                    self.row = 0;
                }
                (Page::Review, Esc | BackTab) => {
                    self.page = Page::Defaults;
                    self.row = 0;
                }
                (Page::Review, Enter) => return Ok(Action::Finish(true)),
                (Page::Review, Char('s' | 'S')) if self.fresh => return Ok(Action::Finish(false)),
                (Page::Agents | Page::Defaults, Down | Char('j')) => {
                    self.row = (self.row + 1) % rows;
                }
                (Page::Agents | Page::Defaults, Up | Char('k')) => {
                    self.row = (self.row + rows - 1) % rows;
                }
                (Page::Defaults, Left | Right | Char(' ')) => {
                    let cycle = |i: usize, len: usize| {
                        if k.code == Left {
                            (i + len - 1) % len
                        } else {
                            (i + 1) % len
                        }
                    };
                    match self.row {
                        0 => self.selected = cycle(self.selected, self.choices.len()),
                        1 => self.policy = cycle(self.policy, POLICIES.len()),
                        2 => self.zen = !self.zen,
                        _ => self.conversational = !self.conversational,
                    }
                }
                _ => (),
            }
        }
    }
}
