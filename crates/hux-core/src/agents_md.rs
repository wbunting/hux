//! Host-local native instruction delivery. No launch injection and no project writes.
#![allow(clippy::format_push_string, clippy::verbose_bit_mask)]
//!
//! Read operations never create state. Mutations lock a private state directory,
//! preflight every target, and journal each atomic rename before publishing it.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, Mode, OFlags, openat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Config;

const BEGIN: &str = "<!-- keel:agents-md:v1 begin -->\n";
const END: &str = "<!-- keel:agents-md:v1 end -->\n";
const LIMIT: u64 = 256 * 1024;
const STATE_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Environment {
    pub variables: BTreeMap<String, String>,
    /// System policy probe; tests supply None rather than reading host settings.
    pub claude_managed_settings: Option<PathBuf>,
}
impl Environment {
    #[must_use]
    pub fn capture() -> Self {
        let mut vars: BTreeMap<String, String> = std::env::vars().collect();
        vars.insert(
            "HOSTNAME".into(),
            rustix::system::uname()
                .nodename()
                .to_string_lossy()
                .into_owned(),
        );
        let managed = if cfg!(target_os = "macos") {
            "/Library/Application Support/ClaudeCode/managed-settings.json"
        } else {
            "/etc/claude-code/managed-settings.json"
        };
        Self {
            variables: vars,
            claude_managed_settings: Some(PathBuf::from(managed)),
        }
    }
    fn value(&self, key: &str) -> Option<&str> {
        self.variables
            .get(key)
            .filter(|v| !v.is_empty())
            .map(String::as_str)
    }
    fn home(&self) -> Result<PathBuf> {
        let home = PathBuf::from(self.value("HOME").context("HOME is not set")?);
        ensure!(home.is_absolute(), "HOME must be absolute");
        Ok(home)
    }
    fn expand(&self, raw: &Path) -> Result<PathBuf> {
        let text = raw.to_str().context("instruction path must be UTF-8")?;
        let path = if text == "~" {
            self.home()?
        } else if let Some(rest) = text.strip_prefix("~/") {
            self.home()?.join(rest)
        } else {
            raw.to_owned()
        };
        ensure!(
            path.is_absolute(),
            "instruction path must be absolute: {}",
            path.display()
        );
        ensure!(
            !path.components().any(|c| matches!(c, Component::ParentDir)),
            "parent traversal in instruction path"
        );
        Ok(path)
    }
    fn dir(&self, key: &str, fallback: PathBuf) -> Result<PathBuf> {
        self.expand(&self.value(key).map_or(fallback, PathBuf::from))
    }
    fn config(&self) -> Result<PathBuf> {
        self.dir("XDG_CONFIG_HOME", self.home()?.join(".config"))
    }
    fn state(&self) -> Result<PathBuf> {
        Ok(self
            .dir("XDG_STATE_HOME", self.home()?.join(".local/state"))?
            .join("keel/agents-md"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub providers: Vec<String>,
    pub destination: Option<PathBuf>,
    /// Materialization, never a claim that a harness has actually loaded it.
    pub status: String,
    pub warnings: Vec<String>,
    pub diff: Option<String>,
    pub confirmation: Option<String>,
    pub revision: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub host: String,
    pub source: PathBuf,
    pub source_digest: Option<String>,
    pub source_error: Option<String>,
    pub entries: Vec<Entry>,
    pub verified_loaded: bool,
}
impl Report {
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = format!("Host: {}\nSource: {}\n", self.host, self.source.display());
        if let Some(error) = &self.source_error {
            out.push_str(&format!("Source unavailable: {error}\n"));
        }
        for entry in &self.entries {
            out.push_str(&format!(
                "{}: {} — {}\n",
                entry.providers.join("/"),
                entry.status,
                entry
                    .destination
                    .as_ref()
                    .map_or_else(|| "no native adapter".into(), |p| p.display().to_string())
            ));
            for warning in &entry.warnings {
                out.push_str(&format!("  warning: {warning}\n"));
            }
            if let Some(token) = &entry.confirmation {
                out.push_str(&format!("  confirmation required: {token}\n"));
            }
            if let Some(diff) = &entry.diff {
                out.push_str(diff);
            }
        }
        out.push_str("Materialization only; loaded context is not verified. Start a new harness session after syncing.\n");
        out
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    uid: u32,
    mode: u32,
}
impl Identity {
    fn of(file: &File) -> Result<Self> {
        let m = file.metadata()?;
        ensure!(m.is_file(), "not a regular file");
        ensure!(
            m.uid() == rustix::process::getuid().as_raw(),
            "file belongs to another user"
        );
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            uid: m.uid(),
            mode: m.mode(),
        })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Snapshot {
    bytes: Vec<u8>,
    identity: Identity,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Owned {
    section: String,
    identity: Identity,
    source: PathBuf,
    source_digest: String,
    /// None means originally absent. Backups are retained even after unsync.
    backup: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pending {
    before: Option<Snapshot>,
    after: Option<Snapshot>,
    owned_after: Option<Owned>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Record {
    version: u8,
    destination: PathBuf,
    committed: Option<Owned>,
    pending: Option<Pending>,
}
impl Record {
    fn resolve(&self, actual: Option<&Snapshot>) -> Result<Option<Owned>> {
        ensure!(self.version == 1, "unknown ownership version");
        if let Some(pending) = &self.pending {
            if actual == pending.after.as_ref() {
                return Ok(pending.owned_after.clone());
            }
            ensure!(
                actual == pending.before.as_ref(),
                "interrupted transaction and destination changed"
            );
        }
        Ok(self.committed.clone())
    }
}

/// Open every path component without following symlinks. Directory-relative
/// operations keep a replacement ancestor from redirecting a write elsewhere.
struct Directory {
    fd: OwnedFd,
}
impl Directory {
    fn open(path: &Path, create: bool) -> Result<Self> {
        ensure!(path.is_absolute(), "directory must be absolute");
        let mut fd = rustix::fs::open(
            "/",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        for component in path.components() {
            let Component::Normal(name) = component else {
                ensure!(
                    matches!(component, Component::RootDir | Component::CurDir),
                    "unsafe path"
                );
                continue;
            };
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            fd = match openat(&fd, name, flags, Mode::empty()) {
                Ok(next) => next,
                Err(rustix::io::Errno::NOENT) if create => {
                    match rustix::fs::mkdirat(&fd, name, Mode::from_raw_mode(0o700)) {
                        Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                        Err(e) => return Err(e.into()),
                    }
                    openat(&fd, name, flags, Mode::empty())?
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("unsafe/unavailable directory {}", path.display())
                    });
                }
            };
        }
        Ok(Self { fd })
    }
    fn require_private(&self) -> Result<()> {
        let stat = rustix::fs::fstat(&self.fd)?;
        ensure!(
            stat.st_uid == rustix::process::getuid().as_raw() && stat.st_mode & 0o077 == 0,
            "agents-md state directory must be owned by you and private (0700)"
        );
        Ok(())
    }
    fn snapshot(&self, name: &std::ffi::OsStr) -> Result<Option<Snapshot>> {
        let fd = match openat(
            &self.fd,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e).context("destination is a symlink or cannot be opened"),
        };
        let mut file = File::from(fd);
        let identity = Identity::of(&file)?;
        let mut bytes = Vec::new();
        (&mut file).take(STATE_LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= STATE_LIMIT,
            "file exceeds 8 MiB safety limit"
        );
        Ok(Some(Snapshot { bytes, identity }))
    }
    fn stage(&self, bytes: &[u8]) -> Result<(String, Snapshot)> {
        let name = format!(".keel-{}", uuid::Uuid::new_v4());
        let fd = openat(
            &self.fd,
            name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?;
        let mut file = File::from(fd);
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok((
            name,
            Snapshot {
                bytes: bytes.to_vec(),
                identity: Identity::of(&file)?,
            },
        ))
    }
    fn publish(&self, staged: &str, name: &std::ffi::OsStr) -> Result<()> {
        rustix::fs::renameat(&self.fd, staged, &self.fd, name)?;
        rustix::fs::fsync(&self.fd)?;
        Ok(())
    }
    fn remove(&self, name: &std::ffi::OsStr) -> Result<()> {
        rustix::fs::unlinkat(&self.fd, name, AtFlags::empty())?;
        rustix::fs::fsync(&self.fd)?;
        Ok(())
    }
    fn save(&self, name: &str, bytes: &[u8]) -> Result<()> {
        // Never replace a symlink, even for our own state.
        self.snapshot(name.as_ref())?;
        let (staged, _) = self.stage(bytes)?;
        self.publish(&staged, name.as_ref())
    }
}
fn snapshot(path: &Path) -> Result<Option<Snapshot>> {
    match Directory::open(path.parent().context("destination has no parent")?, false) {
        Ok(dir) => dir.snapshot(path.file_name().context("destination has no filename")?),
        Err(error)
            if error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn key(path: &Path) -> String {
    format!("{}.json", digest(path.as_os_str().as_encoded_bytes()))
}
fn section(source: &str) -> Result<String> {
    ensure!(
        !source.contains("<!-- keel:agents-md"),
        "source contains reserved Keel markers"
    );
    Ok(format!(
        "{BEGIN}{source}{}{END}",
        if source.ends_with('\n') { "" } else { "\n" }
    ))
}
fn region(bytes: &[u8]) -> Result<Option<std::ops::Range<usize>>> {
    let text = std::str::from_utf8(bytes).context("instruction file is not UTF-8")?;
    let count = text.matches("<!-- keel:agents-md").count();
    if count == 0 {
        return Ok(None);
    }
    ensure!(
        count == 2 && text.matches(BEGIN).count() == 1 && text.matches(END).count() == 1,
        "malformed/duplicate Keel markers"
    );
    let start = text.find(BEGIN).unwrap();
    let end = text.find(END).unwrap() + END.len();
    ensure!(
        end > start + BEGIN.len() && (start == 0 || bytes[start - 1] == b'\n'),
        "malformed Keel marker order/boundary"
    );
    Ok(Some(start..end))
}

pub struct Manager {
    env: Environment,
    config: Config,
    source: PathBuf,
    state: PathBuf,
}
impl Manager {
    /// Call with `Config::load(None, None)`, never the session's project config.
    pub fn new(config: Config, env: Environment) -> Result<Self> {
        let source = env.expand(
            config
                .instructions
                .as_deref()
                .unwrap_or(&env.config()?.join("keel/AGENTS.md")),
        )?;
        let state = env.state()?;
        for name in config.instruction_destinations.keys() {
            ensure!(
                config.providers.contains_key(name),
                "instruction destination names unknown provider {name}"
            );
        }
        Ok(Self {
            env,
            config,
            source,
            state,
        })
    }
    pub fn from_user_config() -> Result<Self> {
        Self::new(Config::load(None, None)?, Environment::capture())
    }
    fn read_source(&self) -> Result<String> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
            .open(&self.source)
            .context("open source")?;
        ensure!(file.metadata()?.is_file(), "source is not a regular file");
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(
            !bytes.is_empty() && bytes.len() as u64 <= LIMIT,
            "source is empty or exceeds 256 KiB"
        );
        let text = String::from_utf8(bytes).context("source is not UTF-8")?;
        section(&text)?;
        Ok(text)
    }
    fn record(&self, destination: &Path) -> Result<Option<Record>> {
        if self.state.exists() {
            Directory::open(&self.state, false)?.require_private()?;
        }
        let Some(raw) = snapshot(&self.state.join(key(destination)))? else {
            return Ok(None);
        };
        let record: Record = serde_json::from_slice(&raw.bytes)?;
        ensure!(
            record.destination == destination,
            "ownership destination mismatch"
        );
        Ok(Some(record))
    }
    fn effective(&self, name: &str, var: &str) -> Option<String> {
        self.config
            .providers
            .get(name)
            .and_then(|p| p.env.get(var))
            .map(String::as_str)
            .or_else(|| self.env.value(var))
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    }
    fn path_for(&self, name: &str, warnings: &mut Vec<String>) -> Result<Option<PathBuf>> {
        if let Some(path) = self.config.instruction_destinations.get(name) {
            return Ok(Some(self.env.expand(path)?));
        }
        let home = self
            .effective(name, "HOME")
            .map_or(self.env.home(), |s| self.env.expand(Path::new(&s)))?;
        let dir = |var: &str, default: PathBuf| -> Result<PathBuf> {
            self.effective(name, var)
                .map_or(Ok(default), |s| self.env.expand(Path::new(&s)))
        };
        let builtin = Config::default();
        let Some(default) = builtin.providers.get(name) else {
            return Ok(None);
        };
        let provider = &self.config.providers[name];
        if provider.command != default.command || provider.driver != default.driver {
            warnings.push("custom command/flags: effective discovery is opaque; configure instruction_destinations explicitly".into());
            return Ok(None);
        }
        Ok(Some(match name {
            "claude" => dir("CLAUDE_CONFIG_DIR", home.join(".claude"))?.join("rules/keel.md"),
            "codex" => dir("CODEX_HOME", home.join(".codex"))?.join("AGENTS.md"),
            "pi" => dir("PI_CODING_AGENT_DIR", home.join(".pi/agent"))?.join("AGENTS.md"),
            "opencode" => dir("XDG_CONFIG_HOME", home.join(".config"))?.join("opencode/AGENTS.md"),
            "gemini" => dir("GEMINI_CLI_HOME", home)?.join(".gemini/GEMINI.md"),
            "agy" => home.join(".gemini/GEMINI.md"),
            "grok" => dir("GROK_HOME", home.join(".grok"))?.join("AGENTS.md"),
            _ => return Ok(None),
        }))
    }
    fn diagnostics(
        &self,
        name: &str,
        path: &Path,
        desired: Option<&str>,
        warnings: &mut Vec<String>,
    ) -> Result<bool> {
        let mut blocked = false;
        if matches!(name, "pi" | "codex") {
            let override_path = path.with_file_name("AGENTS.override.md");
            if override_path.is_file() && (name == "pi" || fs::metadata(&override_path)?.len() > 0)
            {
                warnings.push(format!(
                    "shadowed by {}; never modified",
                    override_path.display()
                ));
                blocked = true;
            }
        }
        if name == "claude" {
            let root = path
                .parent()
                .and_then(Path::parent)
                .context("invalid Claude destination")?;
            for settings in std::iter::once(root.join("settings.json"))
                .chain(self.env.claude_managed_settings.clone())
            {
                if let Ok(text) = fs::read_to_string(&settings) {
                    let value: serde_json::Value = serde_json::from_str(&text)
                        .with_context(|| format!("invalid settings {}", settings.display()))?;
                    let managed_only = ["cc-plugin-agents-md@builtin", "agents-md@builtin"]
                        .iter()
                        .any(|id| {
                            value
                                .get("pluginConfigs")
                                .and_then(|v| v.get(id))
                                .and_then(|v| v.get("options"))
                                .and_then(|v| v.get("instructionFiles"))
                                .and_then(|v| v.as_str())
                                == Some("managed-only")
                        });
                    if managed_only {
                        warnings.push(format!(
                            "user rules disabled by {} (managed-only)",
                            settings.display()
                        ));
                        blocked = true;
                    }
                }
            }
        }
        if name == "gemini" {
            warnings.push(
                "context.fileName/trust may change discovery; verify with /memory show".into(),
            );
        }
        if name == "agy" {
            if desired.is_some_and(|d| d.len() > 24_000) {
                warnings.push("exceeds agy's 24,000-byte file limit".into());
                blocked = true;
            }
            for other in ["AGENTS.md", "config/AGENTS.md", "config/GEMINI.md"] {
                if path.parent().unwrap().join(other).exists() {
                    warnings.push(format!("additional cumulative agy instructions: {other}"));
                }
            }
            warnings.push(
                "agy config/rules/*.md is cumulative; aggregate token budget is not verified"
                    .into(),
            );
        }
        if name == "codex" && desired.is_some_and(|d| d.len() > 32 * 1024) {
            warnings.push(
                "shared instructions exceed Codex's default 32 KiB project-doc budget".into(),
            );
        }
        if name == "pi"
            && self.config.providers[name]
                .command
                .iter()
                .any(|v| v == "--no-context-files")
        {
            blocked = true;
            warnings.push("Pi context discovery disabled".into());
        }
        Ok(blocked)
    }
    fn fallback(&self, names: &[String]) -> Result<Option<PathBuf>> {
        if !names.iter().any(|n| n == "opencode") {
            return Ok(None);
        }
        if self
            .effective("opencode", "OPENCODE_DISABLE_CLAUDE_CODE")
            .is_some_and(|v| v == "1" || v == "true")
        {
            return Ok(None);
        }
        let home = self
            .effective("opencode", "HOME")
            .map_or(self.env.home(), |s| self.env.expand(Path::new(&s)))?;
        let path = home.join(".claude/CLAUDE.md");
        Ok(path.is_file().then_some(path))
    }
    pub fn status(&self, provider: Option<&str>, include_diff: bool) -> Result<Report> {
        if let Some(name) = provider {
            ensure!(
                self.config.providers.contains_key(name),
                "unknown provider {name}"
            );
        }
        let source = self.read_source();
        let desired = source.as_ref().ok().map(|s| section(s)).transpose()?;
        let mut report = Report {
            host: self.env.value("HOSTNAME").unwrap_or("local").to_owned(),
            source: self.source.clone(),
            source_digest: source.as_ref().ok().map(|s| digest(s.as_bytes())),
            source_error: source.as_ref().err().map(|e| format!("{e:#}")),
            entries: Vec::new(),
            verified_loaded: false,
        };
        let mut groups: BTreeMap<PathBuf, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for (name, cfg) in &self.config.providers {
            if !cfg.is_enabled() {
                continue;
            }
            let mut warnings = Vec::new();
            match self.path_for(name, &mut warnings) {
                Ok(Some(path)) => {
                    let group = groups.entry(path).or_default();
                    group.0.push(name.clone());
                    group.1.extend(warnings);
                }
                result => {
                    if provider.is_some_and(|p| p != name) {
                        continue;
                    }
                    if let Err(e) = result {
                        warnings.push(format!("{e:#}"));
                    }
                    report.entries.push(Entry {
                        providers: vec![name.clone()],
                        destination: None,
                        status: "unsupported".into(),
                        warnings,
                        diff: None,
                        confirmation: None,
                        revision: None,
                    });
                }
            }
        }
        for (path, (names, warnings)) in groups {
            if provider.is_some_and(|p| !names.iter().any(|n| n == p)) {
                continue;
            }
            let mut entry = Entry {
                providers: names,
                destination: Some(path.clone()),
                status: "conflict".into(),
                warnings,
                diff: None,
                confirmation: None,
                revision: None,
            };
            let result = (|| -> Result<()> {
                let mut blocked = false;
                for name in &entry.providers {
                    blocked |=
                        self.diagnostics(name, &path, desired.as_deref(), &mut entry.warnings)?;
                }
                // External delivery is recognized by identity, not matching text.
                if fs::canonicalize(&path)
                    .is_ok_and(|p| Some(p) == fs::canonicalize(&self.source).ok())
                {
                    entry.status = if blocked {
                        "shadowed"
                    } else {
                        "externally-managed"
                    }
                    .into();
                    return Ok(());
                }
                let actual = snapshot(&path)?;
                entry.revision = Some(digest(&serde_json::to_vec(&actual)?));
                let record = self.record(&path)?;
                let owned = record
                    .as_ref()
                    .map(|r| r.resolve(actual.as_ref()))
                    .transpose()?
                    .flatten();
                let bytes = actual.as_ref().map_or(&[][..], |s| s.bytes.as_slice());
                ensure!(bytes.len() as u64 <= LIMIT, "destination exceeds 256 KiB");
                let range = region(bytes)?;
                let desired = desired.as_ref().context("source unavailable")?;
                if blocked {
                    entry.status = "shadowed".into();
                    return Ok(());
                }
                let after = if let Some(owned) = owned {
                    let actual = actual.as_ref().context("owned destination removed")?;
                    ensure!(
                        actual.identity == owned.identity,
                        "owned file identity/permissions changed"
                    );
                    let range = range.context("owned section removed")?;
                    ensure!(
                        bytes[range.clone()] == *owned.section.as_bytes(),
                        "managed section edited; refusing overwrite"
                    );
                    if owned.section == *desired {
                        entry.status = "synced".into();
                        return Ok(());
                    }
                    entry.status = "drift".into();
                    [
                        bytes[..range.start].to_vec(),
                        desired.as_bytes().to_vec(),
                        bytes[range.end..].to_vec(),
                    ]
                    .concat()
                } else {
                    ensure!(range.is_none(), "unowned Keel markers; refusing adoption");
                    ensure!(
                        record
                            .as_ref()
                            .is_none_or(|r| r.committed.is_none() || r.pending.is_some()),
                        "owned destination missing/replaced"
                    );
                    entry.status = if actual.is_some() { "adopt" } else { "create" }.into();
                    [desired.as_bytes(), bytes].concat()
                };
                ensure!(
                    after.len() as u64 <= LIMIT,
                    "combined instructions exceed 256 KiB"
                );
                if entry.providers.iter().any(|n| n == "agy") {
                    ensure!(
                        after.len() <= 24_000,
                        "combined file exceeds agy 24,000-byte limit"
                    );
                }
                let fallback = self.fallback(&entry.providers)?;
                if actual.is_none()
                    && let Some(fallback) = &fallback
                {
                    entry.warnings.push(format!("creating this suppresses OpenCode's global {} fallback; preserve that guidance before confirming", fallback.display()));
                }
                if actual.is_some() && entry.status == "adopt"
                    || actual.is_none() && fallback.is_some()
                {
                    let fallback_bytes = fallback
                        .as_ref()
                        .map(fs::read)
                        .transpose()?
                        .unwrap_or_default();
                    entry.confirmation = Some(digest(
                        &[
                            path.as_os_str().as_encoded_bytes(),
                            bytes,
                            after.as_slice(),
                            fallback_bytes.as_slice(),
                        ]
                        .concat(),
                    ));
                }
                if include_diff {
                    entry.diff = Some(diff(&path, bytes, &after));
                }
                Ok(())
            })();
            if let Err(error) = result {
                entry.status = "conflict".into();
                entry.warnings.push(format!("{error:#}"));
            }
            report.entries.push(entry);
        }
        report.entries.sort_by(|a, b| a.providers.cmp(&b.providers));
        Ok(report)
    }
    /// Explicit sync only. Confirmation tokens bind the reviewed bytes and fallback.
    pub fn sync(&self, confirmations: &BTreeSet<String>) -> Result<Report> {
        // Acquire the lock only for an authorized, applicable write plan.
        let preview = self.status(None, false)?;
        ensure!(
            preview.source_error.is_none(),
            "source unavailable; nothing written"
        );
        for entry in &preview.entries {
            ensure!(
                !matches!(entry.status.as_str(), "conflict" | "shadowed"),
                "{}: {}; nothing written",
                entry.providers.join("/"),
                entry.status
            );
            if let Some(token) = &entry.confirmation {
                ensure!(
                    confirmations.contains(token),
                    "explicit confirmation required; nothing written"
                );
            }
        }
        let state = Directory::open(&self.state, true)?;
        let _lock = lock(&state)?;
        let plan = self.status(None, true)?;
        ensure!(
            plan.source_error.is_none(),
            "source unavailable; no destinations changed"
        );
        for entry in &plan.entries {
            ensure!(
                !matches!(entry.status.as_str(), "conflict" | "shadowed"),
                "{}: {}; no destinations changed",
                entry.providers.join("/"),
                entry.status
            );
            if let Some(token) = &entry.confirmation {
                ensure!(
                    confirmations.contains(token),
                    "{} requires explicit adoption/fallback confirmation; no destinations changed",
                    entry.providers.join("/")
                );
            }
        }
        let source = self.read_source()?;
        ensure!(
            Some(digest(source.as_bytes())) == plan.source_digest,
            "source changed during review"
        );
        let desired = section(&source)?;
        for entry in &plan.entries {
            if !matches!(entry.status.as_str(), "create" | "adopt" | "drift") {
                continue;
            }
            let path = entry.destination.as_ref().unwrap();
            // Recompute the reviewed state before each mutation.
            let fresh = self.status(Some(&entry.providers[0]), false)?;
            let now = fresh
                .entries
                .iter()
                .find(|e| e.destination.as_ref() == Some(path))
                .context("destination mapping changed")?;
            ensure!(
                now.status == entry.status
                    && now.confirmation == entry.confirmation
                    && now.revision == entry.revision,
                "destination changed during sync"
            );
            let before = snapshot(path)?;
            ensure!(
                Some(digest(&serde_json::to_vec(&before)?)) == entry.revision,
                "destination changed after preflight"
            );
            ensure!(
                digest(self.read_source()?.as_bytes()) == digest(source.as_bytes()),
                "source changed during sync"
            );
            let record = self.record(path)?;
            let prior = record
                .as_ref()
                .map(|r| r.resolve(before.as_ref()))
                .transpose()?
                .flatten();
            let bytes = before.as_ref().map_or(&[][..], |s| s.bytes.as_slice());
            let after = if let Some(range) = region(bytes)? {
                [
                    bytes[..range.start].to_vec(),
                    desired.as_bytes().to_vec(),
                    bytes[range.end..].to_vec(),
                ]
                .concat()
            } else {
                [desired.as_bytes(), bytes].concat()
            };
            let backup = if let Some(prior) = &prior {
                prior.backup.clone()
            } else if before.is_some() {
                let name = format!("backup-{}", uuid::Uuid::new_v4());
                state.save(&name, bytes)?;
                Some(name)
            } else {
                None
            };
            let owned = Owned {
                section: desired.clone(),
                identity: Identity {
                    dev: 0,
                    ino: 0,
                    uid: 0,
                    mode: 0,
                },
                source: self.source.clone(),
                source_digest: digest(source.as_bytes()),
                backup,
            };
            Self::transaction(&state, path, before, Some(after), prior, Some(owned))?;
        }
        self.status(None, false)
    }
    #[allow(clippy::needless_pass_by_value)]
    fn transaction(
        state: &Directory,
        path: &Path,
        before: Option<Snapshot>,
        after: Option<Vec<u8>>,
        prior: Option<Owned>,
        mut owned_after: Option<Owned>,
    ) -> Result<()> {
        let parent = Directory::open(path.parent().unwrap(), true)?;
        let name = path.file_name().unwrap();
        ensure!(
            parent.snapshot(name)? == before,
            "destination changed before write"
        );
        let staged = after
            .as_ref()
            .map(|bytes| parent.stage(bytes))
            .transpose()?;
        if let (Some(owned), Some((_, snapshot))) = (&mut owned_after, &staged) {
            owned.identity = snapshot.identity.clone();
        }
        let mut record = Record {
            version: 1,
            destination: path.to_owned(),
            committed: prior,
            pending: Some(Pending {
                before: before.clone(),
                after: staged.as_ref().map(|(_, s)| s.clone()),
                owned_after: owned_after.clone(),
            }),
        };
        state.save(&key(path), &serde_json::to_vec(&record)?)?;
        ensure!(
            parent.snapshot(name)? == before && snapshot(path)? == before,
            "destination/ancestor changed before publish"
        );
        if let Some((staged, _)) = staged {
            parent.publish(&staged, name)?;
        } else {
            parent.remove(name)?;
        }
        record.committed = owned_after;
        record.pending = None;
        state.save(&key(path), &serde_json::to_vec(&record)?)?;
        Ok(())
    }
    /// Guarded reversal uses recorded paths, even if config/source has moved.
    pub fn unsync(&self) -> Result<Vec<PathBuf>> {
        if !self.state.exists() {
            return Ok(Vec::new());
        }
        let state = Directory::open(&self.state, false)?;
        let _lock = lock(&state)?;
        let mut actions = Vec::new();
        for entry in fs::read_dir(&self.state)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let raw = state
                .snapshot(path.file_name().unwrap())?
                .context("state vanished")?;
            let record: Record = serde_json::from_slice(&raw.bytes)?;
            ensure!(
                std::ffi::OsStr::new(&key(&record.destination)) == path.file_name().unwrap(),
                "invalid ownership filename"
            );
            ensure!(
                fs::canonicalize(&record.destination)
                    .ok()
                    .is_none_or(|p| Some(p) != fs::canonicalize(&self.source).ok()),
                "owned destination is now the source; refusing unsync"
            );
            let actual = snapshot(&record.destination)?;
            let Some(owned) = record.resolve(actual.as_ref())? else {
                continue;
            };
            let actual = actual.context("owned file missing; refusing unsync")?;
            ensure!(
                actual.identity == owned.identity,
                "owned file identity changed; refusing unsync"
            );
            let range = region(&actual.bytes)?.context("owned section missing")?;
            ensure!(
                actual.bytes[range.clone()] == *owned.section.as_bytes(),
                "managed section edited; refusing unsync"
            );
            let remaining = [
                actual.bytes[..range.start].to_vec(),
                actual.bytes[range.end..].to_vec(),
            ]
            .concat();
            let after = if remaining.is_empty() && owned.backup.is_none() {
                None
            } else {
                Some(remaining)
            };
            actions.push((record.destination, actual, after, owned));
        }
        let mut removed = Vec::new();
        for (path, actual, after, owned) in actions {
            Self::transaction(&state, &path, Some(actual), after, Some(owned), None)?;
            removed.push(path);
        }
        Ok(removed)
    }
}
/// Bounded remote operation contract: all paths are resolved on the execution host.
pub fn execute(
    operation: &str,
    provider: Option<&str>,
    confirmations: &[String],
) -> Result<serde_json::Value> {
    ensure!(
        provider.is_none_or(|p| p.len() <= 128) && confirmations.len() <= 128,
        "request too large"
    );
    ensure!(
        confirmations
            .iter()
            .all(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())),
        "invalid confirmation"
    );
    ensure!(
        operation == "status" || provider.is_none(),
        "provider filtering is status-only"
    );
    ensure!(
        matches!(operation, "status" | "plan" | "apply" | "unsync"),
        "unknown agents-md operation"
    );
    let manager = Manager::from_user_config()?;
    match operation {
        "status" => Ok(serde_json::to_value(manager.status(provider, false)?)?),
        "plan" => Ok(serde_json::to_value(manager.status(None, true)?)?),
        "apply" => Ok(serde_json::to_value(
            manager.sync(&confirmations.iter().cloned().collect())?,
        )?),
        "unsync" => Ok(serde_json::to_value(manager.unsync()?)?),
        _ => bail!("unknown agents-md operation"),
    }
}
fn lock(state: &Directory) -> Result<File> {
    state.require_private()?;
    let fd = openat(
        &state.fd,
        ".lock",
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    let file = File::from(fd);
    Identity::of(&file)?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .context("another agents-md operation is running")?;
    Ok(file)
}
fn diff(path: &Path, before: &[u8], after: &[u8]) -> String {
    // Exact whole-file unified diff, intentionally only included in an explicit plan.
    let lines = |bytes: &[u8]| bytes.split_inclusive(|b| *b == b'\n').count();
    let mut out = format!(
        "--- {} (before)\n+++ {} (after)\n@@ -{},{} +{},{} @@\n",
        path.display(),
        path.display(),
        usize::from(!before.is_empty()),
        lines(before),
        usize::from(!after.is_empty()),
        lines(after)
    );
    for (prefix, bytes) in [('-', before), ('+', after)] {
        for line in String::from_utf8_lossy(bytes).split_inclusive('\n') {
            out.push(prefix);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    out
}

/// Launch diagnostics deliberately reload trusted config, not project instructions.
/// No mutation, no instruction text added to `SessionStartOptions.system_context`.
#[cfg(test)]
#[path = "agents_md_tests.rs"]
mod tests;

pub fn warn_on_launch(provider: &str, effective: &crate::ProviderConfig) {
    let result = Manager::from_user_config().and_then(|mut m| {
        if m.config.instructions.is_none() && !m.source.exists() { return Ok(None); }
        if let Some(trusted) = m.config.providers.get(provider)
            && (trusted.command != effective.command || trusted.env != effective.env || trusted.driver != effective.driver) {
            tracing::warn!(provider, "launch provider differs from trusted user config; native delivery paths may differ (no writes)");
        }
        // Read-only resolution uses actual launch environment/command. Source and
        // explicit delivery destinations still come only from trusted user config.
        m.config.providers.insert(provider.to_owned(), effective.clone());
        m.status(Some(provider), false).map(Some)
    });
    match result {
        Ok(None) => (),
        Ok(Some(report)) => {
            if let Some(error) = &report.source_error {
                tracing::warn!(provider, %error, "shared instruction source unavailable (launch never writes)");
            }
            for entry in report.entries {
                if !matches!(entry.status.as_str(), "synced" | "externally-managed")
                    || !entry.warnings.is_empty()
                {
                    tracing::warn!(provider, status = %entry.status, warnings = ?entry.warnings, "shared instructions: run keel agents-md status (launch never writes)");
                }
            }
        }
        Err(error) => {
            tracing::warn!(provider, %error, "shared instructions status unavailable (launch never writes)");
        }
    }
}
