//! Image prompts reach an offline Pi RPC child intact, directly and through ranked `auto`.

use std::{path::Path, sync::Arc, time::Duration};

use hux_core::{
    ApprovalMode, Config, DriverFactory, ImageAttachment, RankedProvider, RuntimeEvent,
    SessionStartOptions,
};
use hux_drivers::{DefaultDriverFactory, start_selected};
use hux_pi_compat::PiCompatRegistry;

/// Fake `pi --mode rpc`: answers every command and replies to a prompt with the images it got.
const FAKE_PI: &str = r#"
import json, sys

def emit(**msg):
    print(json.dumps(msg), flush=True)

for line in sys.stdin:
    req = json.loads(line)
    cmd = req['type']
    data = {'model': {'provider': 'fixture', 'id': 'test'}} if cmd == 'get_state' else {}
    emit(type='response', id=req['id'], command=cmd, success=True, data=data)
    if cmd == 'prompt':
        imgs = req.get('images', [])
        seen = ';'.join(f"{i['type']}|{i['mimeType']}|{i['data']}" for i in imgs)
        emit(type='agent_start')
        emit(type='message_update', assistantMessageEvent={'type': 'text_delta',
             'delta': f"{req['message']}#{len(imgs)}#{seen}"})
        emit(type='agent_end', messages=[{'role': 'assistant', 'stopReason': 'stop'}])
"#;

fn images() -> Vec<ImageAttachment> {
    vec![
        ImageAttachment {
            data: "iVBORw0KGgo=".into(),
            mime_type: "image/png".into(),
            path: Some("/cache/hux/pastes/a.png".into()),
        },
        ImageAttachment {
            data: "/9j/4AAQ".into(),
            mime_type: "image/jpeg".into(),
            path: None,
        },
    ]
}

async fn reply_for(provider: &str) -> (bool, String) {
    let mut config = Config::default();
    config.pi_compat.enabled = false;
    config.providers.get_mut("pi").unwrap().command =
        vec!["python3".into(), "-u".into(), "-c".into(), FAKE_PI.into()];
    config.defaults.ranking = vec![RankedProvider {
        provider: "pi".into(),
        model: None,
        effort: None,
    }];
    let cwd = Path::new("/tmp");
    let opts =
        SessionStartOptions::new(provider.into(), cwd.into(), ApprovalMode::Yolo, None, None);
    let compat = PiCompatRegistry::load(&config.pi_compat, cwd);
    let factory: Arc<dyn DriverFactory> = Arc::new(DefaultDriverFactory::default());
    let session = start_selected(&config, &factory, &compat, opts)
        .await
        .unwrap();
    let mut rx = session.events;
    let driver = session.driver;
    let supported = driver.supports_image_prompts();
    let dispatch = Arc::clone(&driver).start_registered_prompt_with_images(
        "look /cache/hux/pastes/a.png".into(),
        images(),
        None,
    );
    dispatch.await.unwrap();
    let mut reply = String::new();
    loop {
        match rx.recv().await.unwrap() {
            RuntimeEvent::TextDelta { text } => reply.push_str(&text),
            RuntimeEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    driver.close().await.unwrap();
    (supported, reply)
}

#[tokio::test]
async fn pi_rpc_and_ranked_auto_deliver_every_image() {
    let expected =
        "look /cache/hux/pastes/a.png#2#image|image/png|iVBORw0KGgo=;image|image/jpeg|/9j/4AAQ";
    for provider in ["pi", "auto"] {
        let (supported, reply) = tokio::time::timeout(Duration::from_secs(10), reply_for(provider))
            .await
            .unwrap_or_else(|_| panic!("{provider} image turn timed out"));
        assert!(supported, "{provider} advertises image prompts");
        assert!(
            reply.ends_with(expected),
            "{provider} delivered images intact: {reply}"
        );
    }
}
