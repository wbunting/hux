use std::{path::Path, sync::Arc, time::Duration};

use hux_core::{
    ApprovalMode, Config, DriverFactory, RankedProvider, RuntimeEvent, SessionStartOptions,
};
use hux_drivers::{DefaultDriverFactory, start_selected};
use hux_pi_compat::PiCompatRegistry;

#[tokio::test]
async fn ranked_pi_forwards_idle_monitor_wake_without_settling_the_next_prompt() {
    let script = r#"
import json, sys

def emit(**msg):
    print(json.dumps(msg), flush=True)

def badge(text):
    emit(type='extension_ui_request', id='badge', method='setStatus', statusKey='pi-monitor', statusText=text)

for line in sys.stdin:
    req = json.loads(line)
    cmd = req['type']
    data = {'model': {'provider': 'fixture', 'id': 'test'}} if cmd == 'get_state' else {}
    emit(type='response', id=req['id'], command=cmd, success=True, data=data)
    if cmd == 'prompt':
        emit(type='agent_start')
        if req['message'] == 'arm':
            badge('watching')
            emit(type='agent_end')
            badge('')
            emit(type='agent_start')
        else:
            emit(type='message_update', assistantMessageEvent={'type':'text_delta', 'delta':'next reply'})
        emit(type='agent_end')
"#;
    let mut config = Config::default();
    config.pi_compat.enabled = false;
    config.defaults.store = Some(":memory:".into());
    config.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
    config.defaults.ranking = vec![RankedProvider {
        provider: "pi".into(),
        model: None,
        effort: None,
    }];
    let cwd = Path::new("/tmp");
    let mut opts =
        SessionStartOptions::new("auto".into(), cwd.into(), ApprovalMode::Yolo, None, None);
    opts.emit_unsolicited_events = true;
    opts.quiet_primary = true;
    let compat = PiCompatRegistry::load(&config.pi_compat, cwd);
    let factory: Arc<dyn DriverFactory> = Arc::new(DefaultDriverFactory::default());
    tokio::time::timeout(Duration::from_secs(5), async {
        let session = start_selected(&config, &factory, &compat, opts)
            .await
            .unwrap();
        let mut rx = session.events;
        session.driver.send_prompt("arm").await.unwrap();
        let mut observed = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                RuntimeEvent::Notice { message, .. } if message.starts_with("Auto selected") => {
                    panic!("unexpected selection notice: {message}");
                }
                RuntimeEvent::UiStatus { key, text } if key == "pi-monitor" => {
                    observed.push(if text.unwrap().is_empty() {
                        "clear"
                    } else {
                        "arm"
                    });
                }
                RuntimeEvent::TurnCompleted { .. } => observed.push("settled"),
                RuntimeEvent::BackgroundTurnStarted => observed.push("wake"),
                RuntimeEvent::BackgroundTurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(observed, ["arm", "settled", "clear", "wake"]);
        session.driver.send_prompt("next").await.unwrap();
        let mut reply = String::new();
        loop {
            match rx.recv().await.unwrap() {
                RuntimeEvent::TextDelta { text } => reply.push_str(&text),
                RuntimeEvent::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(reply, "next reply");
        session.driver.close().await.unwrap();
    })
    .await
    .expect("the idle monitor wake should arrive without another user prompt");
}

/// A wake the child starts itself (no user prompt) that ends in a provider
/// outage hands off to the next ranked entry, wrapping around to an earlier one.
#[tokio::test]
async fn ranked_failed_background_wake_hands_off_and_wraps_to_an_earlier_entry() {
    let dir = std::env::temp_dir().join(format!("hux-bg-handoff-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let common = r#"
import json, os, sys

def emit(**msg):
    print(json.dumps(msg), flush=True)

def respond(req):
    cmd = req['type']
    data = {'model': {'provider': 'fixture', 'id': 'test'}} if cmd == 'get_state' else {}
    emit(type='response', id=req['id'], command=cmd, success=True, data=data)
    return cmd
"#;
    // Ranked first, but unavailable when the session starts.
    let backup = format!(
        r#"{common}
if not os.path.exists('backup-started'):
    open('backup-started', 'w').close()
    sys.exit(1)
for line in sys.stdin:
    req = json.loads(line)
    if respond(req) == 'prompt':
        open('backup-received', 'w').write(req['message'])
        emit(type='agent_start')
        emit(type='message_update', assistantMessageEvent={{'type':'text_delta', 'delta':'continued'}})
        emit(type='agent_end', messages=[{{'role':'assistant', 'stopReason':'stop'}}])
"#
    );
    // Last in the ranking: its own wake hits an overloaded upstream.
    let primary = format!(
        r#"{common}
for line in sys.stdin:
    req = json.loads(line)
    if respond(req) == 'prompt':
        emit(type='agent_start')
        emit(type='agent_end', messages=[{{'role':'assistant', 'stopReason':'stop'}}])
        emit(type='agent_start')
        emit(type='message_update', assistantMessageEvent={{'type':'text_delta', 'delta':'checking the monitor'}})
        emit(type='agent_end', messages=[{{'role':'assistant', 'stopReason':'error', 'errorMessage':'503: server_is_overloaded'}}])
"#
    );
    let mut config = Config::default();
    config.pi_compat.enabled = false;
    config.defaults.store = Some(dir.join("sessions.db"));
    let pi = config.providers["pi"].clone();
    for (name, script) in [("backup", backup), ("primary", primary)] {
        let mut provider = pi.clone();
        provider.command = vec!["python3".into(), "-u".into(), "-c".into(), script];
        config.providers.insert(name.into(), provider);
    }
    config.defaults.ranking = ["backup", "primary"]
        .map(|provider| RankedProvider {
            provider: provider.into(),
            model: None,
            effort: None,
        })
        .into();
    let mut opts =
        SessionStartOptions::new("auto".into(), dir.clone(), ApprovalMode::Yolo, None, None);
    opts.emit_unsolicited_events = true;
    opts.quiet_primary = true;
    let compat = PiCompatRegistry::load(&config.pi_compat, &dir);
    let factory: Arc<dyn DriverFactory> = Arc::new(DefaultDriverFactory::default());
    tokio::time::timeout(Duration::from_secs(10), async {
        let session = start_selected(&config, &factory, &compat, opts)
            .await
            .unwrap();
        let mut rx = session.events;
        session.driver.send_prompt("arm").await.unwrap();
        let (mut handoff, mut reply, mut errors) = (false, String::new(), Vec::new());
        let mut selections = Vec::new();
        let stop = loop {
            match rx.recv().await.unwrap() {
                RuntimeEvent::Notice { message, .. } if message.starts_with("Auto handoff") => {
                    assert!(message.contains("overloaded"), "{message}");
                    handoff = true;
                }
                RuntimeEvent::Notice { message, .. } if message.starts_with("Auto selected") => {
                    selections.push(message);
                }
                RuntimeEvent::Error { message, .. } => errors.push(message),
                RuntimeEvent::TextDelta { text } if handoff => reply.push_str(&text),
                RuntimeEvent::BackgroundTurnCompleted { stop_reason, .. } => break stop_reason,
                _ => {}
            }
        };
        assert!(
            errors.is_empty(),
            "the outage should hand off, not error: {errors:?}"
        );
        assert!(handoff);
        assert_eq!(selections, ["Auto selected primary", "Auto selected backup"]);
        assert_eq!(stop, hux_core::StopReason::EndTurn);
        assert_eq!(reply, "continued");
        let received = std::fs::read_to_string(dir.join("backup-received")).unwrap();
        for expected in ["arm", "checking the monitor", "automatic wake"] {
            assert!(
                received.contains(expected),
                "missing {expected}: {received}"
            );
        }
        session.driver.close().await.unwrap();
    })
    .await
    .expect("a failed wake should continue on the next ranked entry");
    let _ = std::fs::remove_dir_all(&dir);
}
