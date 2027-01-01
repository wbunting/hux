#![allow(clippy::unused_self, clippy::assert_is_empty)]
use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    manager: Manager,
}
impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // macOS temp paths can start at /var -> /private/var. Resolve only
        // the fixture root; production sync must still reject symlink traversal.
        let home = tmp.path().canonicalize().unwrap();
        let source = home.join("shared.md");
        fs::write(&source, "# Shared\nHello\n").unwrap();
        let config = Config {
            instructions: Some(source),
            ..Config::default()
        };
        let env = Environment {
            variables: BTreeMap::from([
                ("HOME".into(), home.to_str().unwrap().into()),
                (
                    "XDG_CONFIG_HOME".into(),
                    home.join("config").to_str().unwrap().into(),
                ),
                (
                    "XDG_STATE_HOME".into(),
                    home.join("state").to_str().unwrap().into(),
                ),
                ("HOSTNAME".into(), "test-host".into()),
            ]),
            claude_managed_settings: None,
        };
        Self {
            _tmp: tmp,
            manager: Manager::new(config, env).unwrap(),
        }
    }
    fn home(&self) -> PathBuf {
        self.manager.env.home().unwrap()
    }
    fn path(&self, provider: &str) -> PathBuf {
        self.manager
            .path_for(provider, &mut vec![])
            .unwrap()
            .unwrap()
    }
    fn put(&self, path: &Path, bytes: impl AsRef<[u8]>) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    fn status(&self, provider: &str) -> Entry {
        self.manager
            .status(Some(provider), false)
            .unwrap()
            .entries
            .remove(0)
    }
    fn apply(&self) {
        self.manager.sync(&BTreeSet::new()).unwrap();
    }
    fn confirms(&self) -> BTreeSet<String> {
        self.manager
            .status(None, true)
            .unwrap()
            .entries
            .into_iter()
            .filter_map(|e| e.confirmation)
            .collect()
    }
}

#[test]
fn absent_plan_is_read_only_shared_gemini_and_roundtrip() {
    let f = Fixture::new();
    let plan = f.manager.status(None, true).unwrap();
    assert_eq!(plan.entries.len(), 6);
    assert_eq!(f.path("grok"), f.home().join(".grok/AGENTS.md"));
    assert!(!f.manager.state.exists());
    assert!(!f.path("pi").exists());
    let gemini = f.status("gemini");
    assert_eq!(gemini.providers, ["agy", "gemini"]);
    assert_eq!(gemini.status, "create");
    assert_eq!(plan.host, "test-host");
    assert!(!plan.verified_loaded);
    f.apply();
    assert_eq!(f.status("pi").status, "synced");
    assert_eq!(
        fs::metadata(f.path("pi")).unwrap().permissions().mode() & 0o777,
        0o600
    );
    f.apply(); // idempotent, no second section
    assert_eq!(
        fs::read_to_string(f.path("gemini"))
            .unwrap()
            .matches(BEGIN)
            .count(),
        1
    );
    assert_eq!(f.manager.unsync().unwrap().len(), 6);
    assert!(!f.path("pi").exists());
    assert!(f.manager.unsync().unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(&f.manager.source).unwrap(),
        "# Shared\nHello\n"
    );
    f.apply();
}

#[test]
fn adoption_diff_backup_user_bytes_and_unsync() {
    let f = Fixture::new();
    let path = f.path("codex");
    let original = b"# Local\r\nKeep exactly. No final newline";
    f.put(&path, original);
    let plan = f.manager.status(Some("codex"), true).unwrap();
    assert_eq!(plan.entries[0].status, "adopt");
    assert!(
        plan.entries[0]
            .diff
            .as_ref()
            .unwrap()
            .contains("\\ No newline at end of file")
    );
    assert!(f.manager.sync(&BTreeSet::new()).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(!f.path("pi").exists()); // preflight all before any writes
    f.manager.sync(&f.confirms()).unwrap();
    let record = f.manager.record(&path).unwrap().unwrap();
    let owned = record.committed.unwrap();
    assert_eq!(
        fs::read(f.manager.state.join(owned.backup.unwrap())).unwrap(),
        original
    );
    let mut text = fs::read(&path).unwrap();
    text.extend(b"\nLater user edit\n");
    fs::write(&path, &text).unwrap();
    f.put(&f.manager.source, "Updated defaults\n");
    assert_eq!(f.status("codex").status, "drift");
    f.apply();
    assert!(
        fs::read(&path)
            .unwrap()
            .ends_with(b"# Local\r\nKeep exactly. No final newline\nLater user edit\n")
    );
    f.manager.unsync().unwrap();
    assert_eq!(
        fs::read(&path).unwrap(),
        [original.as_slice(), b"\nLater user edit\n"].concat()
    );
}

#[test]
fn foreign_symlinks_and_stow_delivery_never_written() {
    let f = Fixture::new();
    let pi = f.path("pi");
    fs::create_dir_all(pi.parent().unwrap()).unwrap();
    symlink(&f.manager.source, &pi).unwrap();
    assert_eq!(f.status("pi").status, "externally-managed");
    f.apply();
    f.manager.unsync().unwrap();
    assert!(fs::symlink_metadata(&pi).unwrap().is_symlink());
    let foreign = f.home().join("foreign.md");
    f.put(&foreign, "foreign");
    fs::remove_file(&pi).unwrap();
    symlink(&foreign, &pi).unwrap();
    assert_eq!(f.status("pi").status, "conflict");
    assert!(f.manager.sync(&f.confirms()).is_err());
    assert_eq!(fs::read_to_string(foreign).unwrap(), "foreign");
}

#[test]
fn ancestor_symlink_directory_and_dangling_link_are_conflicts() {
    let f = Fixture::new();
    let outside = f.home().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, f.home().join(".codex")).unwrap();
    assert_eq!(f.status("codex").status, "conflict");
    assert!(f.manager.sync(&f.confirms()).is_err());
    assert!(!outside.join("AGENTS.md").exists());
    fs::remove_file(f.home().join(".codex")).unwrap();
    fs::create_dir_all(f.path("codex")).unwrap();
    assert_eq!(f.status("codex").status, "conflict");
    fs::remove_dir(f.path("codex")).unwrap();
    symlink("missing", f.path("codex")).unwrap();
    assert_eq!(f.status("codex").status, "conflict");
}

#[test]
fn overrides_block_even_stow_and_empty_codex_override_does_not() {
    let f = Fixture::new();
    let pi = f.path("pi");
    f.put(&pi.with_file_name("AGENTS.override.md"), "");
    symlink(&f.manager.source, &pi).unwrap();
    assert_eq!(f.status("pi").status, "shadowed");
    assert!(f.manager.sync(&f.confirms()).is_err());
    fs::remove_file(pi.with_file_name("AGENTS.override.md")).unwrap();
    let codex = f.path("codex");
    f.put(&codex.with_file_name("AGENTS.override.md"), "override");
    assert_eq!(f.status("codex").status, "shadowed");
    fs::write(codex.with_file_name("AGENTS.override.md"), "").unwrap();
    assert_eq!(f.status("codex").status, "create");
    f.apply();
}

#[test]
fn malformed_duplicate_unowned_and_edited_sections_are_conflicts() {
    for text in [
        BEGIN.to_owned(),
        format!("{END}{BEGIN}"),
        format!("{BEGIN}a\n{END}{BEGIN}b\n{END}"),
        format!("{BEGIN}a\n{END}"),
    ] {
        let f = Fixture::new();
        f.put(&f.path("pi"), text);
        assert_eq!(f.status("pi").status, "conflict");
        assert!(f.manager.sync(&f.confirms()).is_err());
    }
    let f = Fixture::new();
    f.apply();
    let path = f.path("pi");
    let changed = fs::read_to_string(&path)
        .unwrap()
        .replace("Hello", "edited");
    fs::write(&path, changed).unwrap();
    assert_eq!(f.status("pi").status, "conflict");
    assert!(f.manager.unsync().is_err());
    assert!(f.path("claude").exists()); // unsync preflight avoids partial rollback
}

#[test]
fn source_drift_and_file_replacement_detected() {
    let f = Fixture::new();
    f.apply();
    fs::write(&f.manager.source, "New defaults\n").unwrap();
    assert_eq!(f.status("pi").status, "drift");
    f.apply();
    assert_eq!(f.status("pi").status, "synced");
    let path = f.path("pi");
    let bytes = fs::read(&path).unwrap();
    let replacement = path.with_extension("new");
    fs::write(&replacement, bytes).unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(f.status("pi").status, "conflict");
    assert!(f.manager.unsync().is_err());
}

#[test]
fn fallback_requires_content_bound_explicit_confirmation() {
    let f = Fixture::new();
    let fallback = f.home().join(".claude/CLAUDE.md");
    f.put(&fallback, "Local Claude guidance\n");
    let entry = f.status("opencode");
    assert_eq!(entry.status, "create");
    assert!(entry.warnings.iter().any(|w| w.contains("suppresses")));
    assert!(entry.confirmation.is_some());
    let confirmations = f.confirms();
    f.put(&fallback, "Changed fallback\n");
    assert!(f.manager.sync(&confirmations).is_err());
    assert!(!f.path("opencode").exists());
    f.manager.sync(&f.confirms()).unwrap();
    assert_eq!(fs::read_to_string(fallback).unwrap(), "Changed fallback\n");
}

#[test]
fn custom_providers_are_unsupported_until_explicit_and_env_profiles_resolve() {
    let mut f = Fixture::new();
    let cfg = f.manager.config.providers["pi"].clone();
    f.manager.config.providers.insert("custom".into(), cfg);
    assert_eq!(f.status("custom").status, "unsupported");
    f.manager
        .config
        .instruction_destinations
        .insert("custom".into(), f.home().join("custom/NOTES.md"));
    assert_eq!(f.status("custom").status, "create");
    let other = f.home().join("other-home");
    f.manager
        .config
        .providers
        .get_mut("gemini")
        .unwrap()
        .env
        .insert("GEMINI_CLI_HOME".into(), other.to_str().unwrap().into());
    assert_eq!(f.path("gemini"), other.join(".gemini/GEMINI.md"));
    assert_ne!(f.path("agy"), f.path("gemini"));
    let codex_home = f.home().join("profile");
    f.manager
        .env
        .variables
        .insert("CODEX_HOME".into(), codex_home.to_str().unwrap().into());
    assert_eq!(f.path("codex"), codex_home.join("AGENTS.md"));
    f.manager.config.providers.get_mut("pi").unwrap().command = vec!["wrapper".into()];
    assert_eq!(f.status("pi").status, "unsupported");
}

#[test]
fn unsync_uses_recorded_paths_without_source_and_preserves_new_user_text() {
    let mut f = Fixture::new();
    f.apply();
    let path = f.path("pi");
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend(b"User after sync\n");
    fs::write(&path, bytes).unwrap();
    fs::remove_file(&f.manager.source).unwrap();
    f.manager.config.providers.clear();
    f.manager.unsync().unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "User after sync\n");
}

#[test]
fn crash_journal_recovers_both_sides_of_atomic_publish() {
    let f = Fixture::new();
    f.apply();
    let path = f.path("pi");
    let state = Directory::open(&f.manager.state, false).unwrap();
    let mut record = f.manager.record(&path).unwrap().unwrap();
    let before = snapshot(&path).unwrap();
    let parent = Directory::open(path.parent().unwrap(), false).unwrap();
    let next_section = section("Next\n").unwrap();
    let (staged, after) = parent.stage(next_section.as_bytes()).unwrap();
    let mut next_owned = record.committed.clone().unwrap();
    next_owned.section = next_section;
    next_owned.identity = after.identity.clone();
    record.pending = Some(Pending {
        before,
        after: Some(after),
        owned_after: Some(next_owned),
    });
    state
        .save(&key(&path), &serde_json::to_vec(&record).unwrap())
        .unwrap();
    assert_eq!(f.status("pi").status, "synced"); // before rename
    parent.publish(&staged, path.file_name().unwrap()).unwrap();
    assert_eq!(f.status("pi").status, "drift"); // after rename, before final manifest
    f.manager.unsync().unwrap();
    assert!(!path.exists());
}

#[test]
fn locking_permissions_limits_and_reserved_markers() {
    let f = Fixture::new();
    let state = Directory::open(&f.manager.state, true).unwrap();
    let held = lock(&state).unwrap();
    assert!(f.manager.sync(&BTreeSet::new()).is_err());
    drop(held);
    fs::write(&f.manager.source, "a".repeat(24_001)).unwrap();
    assert_eq!(f.status("agy").status, "shadowed");
    assert!(f.manager.sync(&BTreeSet::new()).is_err());
    fs::write(&f.manager.source, BEGIN).unwrap();
    assert!(
        f.manager
            .status(None, false)
            .unwrap()
            .source_error
            .is_some()
    );
}

#[test]
fn unsync_never_rewrites_replaced_symlink_and_permissions_are_guarded() {
    let f = Fixture::new();
    f.apply();
    let path = f.path("pi");
    let foreign = f.home().join("private-dotfiles.md");
    f.put(&foreign, "untouched\n");
    fs::remove_file(&path).unwrap();
    symlink(&foreign, &path).unwrap();
    assert!(f.manager.unsync().is_err());
    assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(foreign).unwrap(), "untouched\n");
    let g = Fixture::new();
    g.apply();
    fs::set_permissions(g.path("codex"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(g.status("codex").status, "conflict");
    assert!(g.manager.unsync().is_err());
}

#[test]
fn transaction_rejects_changed_bytes_after_preflight() {
    let f = Fixture::new();
    f.apply();
    let path = f.path("pi");
    let before = snapshot(&path).unwrap();
    let prior = f.manager.record(&path).unwrap().unwrap().committed;
    let mut updated = before.as_ref().unwrap().bytes.clone();
    updated.extend(b"concurrent local edit\n");
    fs::write(&path, &updated).unwrap();
    let state = Directory::open(&f.manager.state, false).unwrap();
    assert!(Manager::transaction(&state, &path, before, None, prior, None).is_err());
    assert_eq!(fs::read(path).unwrap(), updated);
}

#[test]
fn managed_only_claude_settings_block_rules() {
    let f = Fixture::new();
    f.put(&f.home().join(".claude/settings.json"), r#"{"pluginConfigs":{"cc-plugin-agents-md@builtin":{"options":{"instructionFiles":"managed-only"}}}}"#);
    assert_eq!(f.status("claude").status, "shadowed");
    assert!(f.manager.sync(&f.confirms()).is_err());
}

#[test]
fn lua_schema_roundtrip_and_project_values_not_used_by_manager_loader() {
    let mut config = Config::default();
    config.merge_lua_str(r"keel.agent { instructions = '~/shared.md', instruction_destinations = { custom = '~/custom.md' } }", Path::new("init.lua")).unwrap();
    assert_eq!(config.instructions, Some(PathBuf::from("~/shared.md")));
    assert_eq!(
        config.instruction_destinations["custom"],
        PathBuf::from("~/custom.md")
    );
    // Only the user-config loader is used by execute/warn_on_launch; no cwd argument.
    assert!(execute("not-an-operation", None, &[]).is_err());
}
