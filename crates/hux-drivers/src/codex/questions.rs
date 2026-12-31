use std::collections::VecDeque;

use hux_core::{RuntimeEvent, UiDialogKind, UiDialogRequest, UiDialogResponse};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

// Hux has one dialog slot. Keep a Codex request together until all questions
// have been answered, and preserve the original JSON-RPC id (number or string).
#[derive(Default)]
pub(super) struct Questions {
    queue: VecDeque<Batch>,
    serial: u64,
}

struct Batch {
    rpc_id: Value,
    pending: VecDeque<Value>,
    answers: Value,
    custom: bool,
}

impl Questions {
    pub fn clear(&mut self) {
        self.queue.clear();
    }
    pub fn push(
        &mut self,
        id: Value,
        params: &Value,
        tx: &UnboundedSender<RuntimeEvent>,
        stdin: &UnboundedSender<String>,
    ) {
        let pending = params["questions"].as_array().cloned().unwrap_or_default();
        // The current dialog UI has no masked input mode. Never ask for secrets in plaintext.
        if pending.is_empty()
            || pending.iter().any(|q| {
                q["isSecret"] == true
                    || q["id"].as_str().is_none()
                    || q["question"].as_str().is_none()
            })
        {
            let _ = stdin.send(json!({"id":id,"result":{"answers":{}}}).to_string());
            return;
        }
        self.queue.push_back(Batch {
            rpc_id: id,
            pending: pending.into(),
            answers: json!({}),
            custom: false,
        });
        if self.queue.len() == 1 {
            self.show(tx);
        }
    }

    fn show(&mut self, tx: &UnboundedSender<RuntimeEvent>) {
        let Some(batch) = self.queue.front() else {
            return;
        };
        let q = &batch.pending[0];
        self.serial += 1;
        let mut options = Vec::new();
        let mut details = Vec::new();
        if !batch.custom {
            for option in q["options"].as_array().into_iter().flatten() {
                if let Some(label) = option["label"].as_str() {
                    options.push(label.to_owned());
                    if let Some(desc) = option["description"].as_str().filter(|s| !s.is_empty()) {
                        details.push(format!("{label}: {desc}"));
                    }
                }
            }
            if !options.is_empty() && q["isOther"] == true {
                options.push("Other…".into());
            }
        }
        let _ = tx.send(RuntimeEvent::UiDialogRequested(UiDialogRequest {
            request_id: format!("codex-question-{}", self.serial),
            kind: if options.is_empty() {
                UiDialogKind::Input
            } else {
                UiDialogKind::Select
            },
            title: q["question"].as_str().unwrap().to_owned(),
            message: (!details.is_empty()).then(|| details.join("\n")),
            options,
            placeholder: None,
            prefill: None,
        }));
    }

    pub fn answer(
        &mut self,
        id: &str,
        response: UiDialogResponse,
        tx: &UnboundedSender<RuntimeEvent>,
        stdin: &UnboundedSender<String>,
    ) -> bool {
        let Some(batch) = self.queue.front_mut() else {
            return false;
        };
        if id != format!("codex-question-{}", self.serial) {
            return false;
        }
        if let UiDialogResponse::Value { value } = response {
            let q = &batch.pending[0];
            if !batch.custom && q["isOther"] == true && value == "Other…" {
                batch.custom = true;
            } else {
                batch.answers[q["id"].as_str().unwrap()] = json!({"answers":[value]});
                batch.pending.pop_front();
                batch.custom = false;
            }
        } else {
            batch.pending.clear();
            batch.answers = json!({});
        }
        if batch.pending.is_empty() {
            let batch = self.queue.pop_front().unwrap();
            let _ = stdin
                .send(json!({"id":batch.rpc_id,"result":{"answers":batch.answers}}).to_string());
        }
        self.show(tx);
        true
    }
}
