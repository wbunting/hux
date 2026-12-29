//! Run both native wire protocols against temporary, credential-free account homes.
use std::{fs, path::Path, sync::Arc, time::Duration};

use hux_core::{
    ApprovalMode, Config, DriverFactory, RankedProvider, RuntimeEvent, SessionStartOptions,
    StopReason,
};
use hux_drivers::{DefaultDriverFactory, start_selected};
use hux_pi_compat::PiCompatRegistry;

const FAKE: &str = r"
import json, os, sys
from pathlib import Path
kind, case = sys.argv[1:3]
claude = kind == 'claude'
key = 'CLAUDE_CONFIG_DIR' if claude else 'CODEX_HOME'
home = Path(os.environ[key])
assert home.is_dir() and home.parent == Path.cwd()
assert not any(k in os.environ for k in (['ANTHROPIC_API_KEY', 'CLAUDE_CODE_OAUTH_TOKEN'] if claude else ['CODEX_API_KEY', 'OPENAI_API_KEY']))
assert '--resume' not in sys.argv
name = home.name
with open('starts', 'a') as f: print(name, file=f)
def emit(**msg): print(json.dumps(msg), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    method = m.get('method')
    if m.get('type') == 'control_request':
        emit(type='control_response', response=dict(subtype='success', request_id=m['request_id'], response={}))
        emit(type='system', subtype='init', session_id=name, model='same')
    elif method == 'initialize': emit(id=m['id'], result={})
    elif method == 'thread/resume': raise AssertionError('cross-account resume')
    elif method == 'thread/start': emit(id=m['id'], result=dict(thread=dict(id=name)))
    elif method == 'turn/start' or m.get('type') == 'user':
        if not claude: emit(id=m['id'], result=dict(turn=dict(id='turn')))
        if case == 'disconnect': sys.exit(0)
        if case == 'tool':
            if claude: emit(type='assistant', message=dict(content=[dict(type='tool_use', id='t', name='Bash')]))
            else: emit(method='item/started', params=dict(item=dict(type='commandExecution', id='t')))
        fail = name.endswith('-work')
        msg = {'quota':'quota exhausted', 'auth':'401 unauthorized', 'ordinary':'bad request 503', 'tool':'overloaded'}.get(case, '503 Service Unavailable')
        if claude: emit(type='result', is_error=fail, result=msg if fail else '')
        else: emit(method='turn/completed', params=dict(turn=dict(status='failed', error=dict(message=msg)) if fail else dict(status='completed')))
";

async fn exercise(kind: &str, case: &str) {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&root).unwrap();
    let mut cfg = Config::default();
    cfg.merge_lua_str(
        include_str!("../../../examples/accounts.lua"),
        Path::new("init.lua"),
    )
    .unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.defaults.provider, "claude_work");
    assert!(cfg.providers.contains_key("opencode"));
    cfg.defaults.ranking.clear();
    for label in ["work", "lab"] {
        let provider = format!("{kind}_{label}");
        let profile = cfg.providers.get_mut(&provider).unwrap();
        let dir = profile.env.values_mut().next().unwrap();
        assert!(dir.ends_with(&format!("/{kind}-{label}")));
        let path = root.join(format!("{kind}-{label}"));
        fs::create_dir(&path).unwrap();
        *dir = path.to_string_lossy().into_owned();
        profile.command = ["python3", "-u", "-c", FAKE, kind, case]
            .map(String::from)
            .to_vec();
        cfg.defaults.ranking.push(RankedProvider {
            provider,
            model: Some("same".into()),
            effort: None,
        });
    }
    cfg.validate().unwrap();
    let factory: Arc<dyn DriverFactory> = Arc::new(DefaultDriverFactory::default());
    let registry = PiCompatRegistry::load(&cfg.pi_compat, &root);
    let target = if case == "pinned" {
        format!("{kind}_work")
    } else {
        "auto".into()
    };
    let mut opts = SessionStartOptions::new(target, root.clone(), ApprovalMode::Ask, None, None);
    opts.ephemeral = true;
    // A removed alias must never lend its native ID to a same-model replacement.
    if case == "outage" {
        opts.resume_native_id = Some(
            serde_json::json!({
                "auto": 1, "provider": format!("{kind}_removed"), "model": "same", "native": "old"
            })
            .to_string(),
        );
    }
    let mut started = start_selected(&cfg, &factory, &registry, opts)
        .await
        .unwrap();
    started.driver.send_prompt("test").await.unwrap();
    let reason = loop {
        match started.events.recv().await.unwrap() {
            RuntimeEvent::TurnCompleted { stop_reason, .. } => break stop_reason,
            RuntimeEvent::Notice { message, .. } => {
                assert!(!message.contains(root.to_str().unwrap()))
            }
            _ => (),
        }
    };
    let starts = fs::read_to_string(root.join("starts")).unwrap();
    if case == "outage" {
        assert_eq!(reason, StopReason::EndTurn);
        assert_eq!(starts, format!("{kind}-work\n{kind}-lab\n"));
        assert_eq!(
            started.driver.current_model().unwrap(),
            format!("{kind}_lab:same")
        );
        let cursor: serde_json::Value =
            serde_json::from_str(&started.driver.native_session_id().unwrap()).unwrap();
        assert_eq!(cursor["provider"], format!("{kind}_lab"));
        assert_eq!(cursor["native"], format!("{kind}-lab"));
    } else {
        assert_eq!(reason, StopReason::Error, "{kind}: {case}");
        assert_eq!(starts, format!("{kind}-work\n"), "{case}");
    }
    started.driver.close().await.unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn native_account_routing() {
    for case in [
        "outage",
        "quota",
        "auth",
        "tool",
        "ordinary",
        "pinned",
        "disconnect",
    ] {
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(exercise("claude", case), exercise("codex", case));
        })
        .await
        .unwrap_or_else(|_| panic!("timed out: {case}"));
    }
}
