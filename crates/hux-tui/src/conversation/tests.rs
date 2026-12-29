use super::*;
use hux_core::ToolCallStatus;

const IDLE: Live = Live { busy: false, blocked: false };
const BUSY: Live = Live { busy: true, blocked: false };
const BLOCKED: Live = Live { busy: true, blocked: true };

/// A session driven by hand: no clock, no model.
struct Sim {
    c: Conversation,
    items: Transcript,
    start: Instant,
    now: Instant,
}

impl Sim {
    fn new() -> Self {
        let now = Instant::now();
        let items = Transcript::default();
        let target = ProviderTarget { provider: "pi".into(), model: Some("luna".into()), effort: None };
        Self {
            c: Conversation::new(ConversationConfig::default(), target, &items, IDLE, now),
            items,
            start: now,
            now,
        }
    }

    fn prompt(&mut self, text: &str) {
        self.items.push(TranscriptItem::User { text: text.into() });
        self.c.begin(&self.items, Some(text), self.now);
    }

    fn agent(&mut self, text: &str) {
        self.items.push(TranscriptItem::Assistant {
            provider: "pi".into(),
            model: Some("opus".into()),
            thinking: "PRIVATE THOUGHT".into(),
            text: text.into(),
        });
    }

    fn tool(&mut self) {
        self.items.push(TranscriptItem::Tool {
            id: "t".into(),
            title: "SECRET-TITLE".into(),
            kind: Some("bash".into()),
            status: ToolCallStatus::Completed,
            input: Some(serde_json::json!({"command": "SECRET-INPUT"})),
            output: Some("SECRET-OUTPUT".into()),
            images: Vec::new(),
        });
    }

    /// Poll every 120 ms up to `secs` after the start, like the event loop. Returns the asks.
    fn until(&mut self, secs: f64, live: Live) -> Vec<Ask> {
        let end = self.start + Duration::from_secs_f64(secs);
        let mut asks = Vec::new();
        while self.now < end {
            self.now += Duration::from_millis(120);
            self.c.poll(&self.items, live, self.now);
            asks.extend(self.c.take_asks());
        }
        asks
    }

    fn end(&mut self, ending: Ending) -> Vec<Ask> {
        self.c.finish(&self.items, ending, IDLE, self.now);
        self.c.take_asks()
    }

    fn reply(&mut self, id: u64, text: &str) -> bool {
        self.c.deliver(&self.items, (id, Ok(text.into())), self.now)
    }

    fn fail(&mut self, id: u64) {
        self.c.deliver(&self.items, (id, Err("model_not_found".into())), self.now);
    }

    /// The conversation as `role: text` lines.
    fn shown(&self) -> Vec<String> {
        self.c
            .view()
            .iter()
            .map(|item| match item {
                TranscriptItem::User { text } => format!("you: {text}"),
                TranscriptItem::Assistant { text, thinking, .. } => {
                    assert!(thinking.is_empty());
                    format!("it: {text}")
                }
                TranscriptItem::System { text, .. } => format!("note: {text}"),
                other => panic!("must not be shown: {other:?}"),
            })
            .collect()
    }
}

fn long_reply() -> String {
    format!("The build failed on the linker step. {}", "Some detail about the toolchain. ".repeat(20))
}

#[test]
fn native_activity_is_transient_throttled_and_cancelled() {
    let mut s = Sim::new();
    s.c.native_view = true;
    s.prompt("Check startup");
    s.agent("I’ll check the startup benchmark.");
    s.tool();
    if let TranscriptItem::Tool { input, .. } = s.items.last_mut().unwrap() {
        *input = Some(serde_json::json!({"command": "cargo test SECRET-ARG"}));
    }
    let ack = s.until(1., BUSY).pop().unwrap();
    s.reply(ack.id, "I’ll check startup.");
    let shown = s.shown();
    let ask = s.until(6., BUSY).pop().unwrap();
    assert_eq!(ask.brief.kind, BriefKind::Activity);
    assert!(ask.brief.prompt.contains("running tests"));
    assert!(!ask.brief.prompt.contains("SECRET") && !ask.brief.prompt.contains("PRIVATE"));
    assert!(s.reply(ask.id, "Running the startup tests…"));
    assert_eq!(s.c.activity_label(), Some("Running the startup tests"));
    assert_eq!(s.shown(), shown);
    assert!(s.until(10., BUSY).is_empty());
    s.tool();
    assert!(s.until(12., BUSY).is_empty());
    assert_eq!(s.c.activity_label(), None);
    let stale = s.until(14., BUSY).pop().unwrap();
    s.until(15., BLOCKED);
    assert!(!s.reply(stale.id, "Checking the benchmark"));
    assert_eq!(s.c.activity_label(), None);
    s.end(Ending::Cancelled);
    assert_eq!(s.c.activity_label(), None);
}

#[test]
fn a_quick_turn_is_just_answered() {
    let mut s = Sim::new();
    s.prompt("what port does it use?");
    s.agent("It uses port 8080.");
    assert!(s.until(3.0, BUSY).is_empty(), "no acknowledgement");
    assert!(s.end(Ending::Done).is_empty(), "no presenter call at all");
    assert!(!s.c.presenting());
    assert_eq!(s.shown(), ["you: what port does it use?", "it: It uses port 8080."]);
}

#[test]
fn a_long_reply_is_reworded_and_nothing_private_is_sent() {
    let mut s = Sim::new();
    s.prompt("fix the build");
    s.agent("Looking at the linker flags.");
    s.tool();
    s.agent(&long_reply());
    let asks = s.end(Ending::Done);
    assert_eq!(asks.len(), 1);
    let sent = format!("{}{}", asks[0].brief.system(), asks[0].brief.prompt);
    assert!(sent.contains("Looking at the linker flags"));
    assert!(!sent.contains("PRIVATE") && !sent.contains("SECRET"), "{sent}");
    assert!(s.c.presenting());
    assert_eq!(s.shown().len(), 1, "the raw reply never flashes up");
    assert!(s.reply(asks[0].id, "The build failed at the linker step."));
    assert_eq!(s.shown(), ["you: fix the build", "it: The build failed at the linker step."]);
    assert!(!s.c.presenting());
    assert_eq!(s.items.len(), 4, "the full record is untouched");
    // A repeated completion event presents nothing twice.
    assert!(s.end(Ending::Done).is_empty());
    assert_eq!(s.shown().len(), 2);
}

#[test]
fn using_a_tool_gets_an_immediate_acknowledgement() {
    let mut s = Sim::new();
    s.prompt("look up all the keel sessions");
    assert!(s.until(1.0, BUSY).is_empty(), "it might still just answer");
    s.tool();
    let mut asks = s.until(1.2, BUSY);
    assert_eq!(asks.len(), 1);
    let ask = asks.remove(0);
    assert_eq!(ask.brief.kind, BriefKind::Ack);
    assert!(!ask.brief.prompt.contains("SECRET"));
    s.until(3.0, BUSY);
    assert!(s.reply(ask.id, "Let me pull up the open sessions."));
    assert_eq!(s.shown(), ["you: look up all the keel sessions", "it: Let me pull up the open sessions."]);
    // Once is enough, however long the silent work goes on.
    for _ in 0..30 {
        s.tool();
    }
    assert!(s.until(300.0, BUSY).is_empty());
    s.agent("There are 16.");
    s.end(Ending::Done);
    assert_eq!(s.shown().last().unwrap(), "it: There are 16.");
}

#[test]
fn a_long_silent_think_is_acknowledged_too() {
    let mut s = Sim::new();
    s.prompt("which design is better?");
    assert!(s.until(5.5, BUSY).is_empty());
    let asks = s.until(7.0, BUSY);
    assert_eq!((asks.len(), asks[0].brief.kind), (1, BriefKind::Ack));
    assert!(asks[0].brief.prompt.contains("thinking it through"));
}

#[test]
fn an_answer_that_beats_the_acknowledgement_replaces_it() {
    let mut s = Sim::new();
    s.prompt("what port is it?");
    s.tool();
    let ask = s.until(0.5, BUSY).remove(0);
    s.agent("It uses");
    assert!(!s.reply(ask.id, "Let me check the config."), "the answer is being written");
    // It was only a remark: more work follows, so the acknowledgement is due after all.
    s.tool();
    let ask = s.until(1.0, BUSY).remove(0);
    assert_eq!(ask.brief.kind, BriefKind::Ack);
    s.agent("It uses port 8080.");
    s.end(Ending::Done);
    assert!(!s.reply(ask.id, "Let me check the config."), "too late");
    assert_eq!(s.shown(), ["you: what port is it?", "it: It uses port 8080."]);
}

#[test]
fn a_slow_turn_gets_a_grounded_update_then_quiet() {
    let mut s = Sim::new();
    s.prompt("why is startup slow?");
    s.agent("I'll profile the startup path before changing anything.");
    s.tool();
    let asks = s.until(1.0, BUSY);
    assert_eq!((asks.len(), asks[0].brief.kind), (1, BriefKind::Ack));
    let prompt = &asks[0].brief.prompt;
    assert!(prompt.contains("running commands") && !prompt.contains("SECRET"), "{prompt}");
    assert!(s.reply(asks[0].id, "I'm profiling the startup path first."));
    // Tools keep running with nothing said: nothing to report, however long it takes.
    for _ in 0..20 {
        s.tool();
    }
    assert!(s.until(300.0, BUSY).is_empty());
    // A finding is worth another look, and the presenter knows what was already said.
    s.agent("Loading the font cache takes 1.8 seconds of the 2.1 second startup.");
    s.tool();
    let asks = s.until(303.0, BUSY);
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].brief.kind, BriefKind::Update);
    assert!(asks[0].brief.prompt.contains("<already_said_to_user>\nI'm profiling"));
    assert!(!asks[0].brief.prompt.contains("before changing anything"), "only what is new");
    assert!(!s.reply(asks[0].id, "SKIP"));
    assert_eq!(s.shown().len(), 2);
}

#[test]
fn small_talk_and_bare_tool_activity_earn_no_updates() {
    let mut s = Sim::new();
    s.prompt("fix the login bug");
    s.tool();
    let ask = s.until(0.5, BUSY).remove(0);
    s.reply(ask.id, "I'll find where the login breaks.");
    s.agent("Let me take a look at the code.");
    for _ in 0..50 {
        s.tool();
    }
    assert!(s.until(120.0, BUSY).is_empty());
}

#[test]
fn a_short_follow_up_carries_what_it_answers() {
    let mut s = Sim::new();
    s.prompt("export it");
    s.agent("Split by month, or compress?");
    s.end(Ending::Done);
    s.prompt("the first one");
    s.agent(&long_reply());
    let ask = s.end(Ending::Done).remove(0);
    assert!(ask.brief.prompt.contains("<previously_said_to_user>\nSplit by month, or compress?"));
}

#[test]
fn updates_are_throttled_and_capped() {
    let mut s = Sim::new();
    s.prompt("migrate everything");
    let (mut sent, mut times, mut asked) = (0, Vec::new(), 0);
    // An agent that narrates constantly for half an hour.
    for step in 0..900 {
        s.agent(&format!("Finished converting module-{step} and moving on to the next one."));
        s.tool();
        for ask in s.until(f64::from(step) * 2.0 + 2.0, BUSY) {
            asked += 1;
            let words = ["alpha beta gamma", "delta epsilon zeta", "eta theta iota", "kappa lambda mu", "nu xi omicron"];
            assert!(s.reply(ask.id, words[sent]));
            sent += 1;
            times.push((s.now - s.start).as_secs());
        }
    }
    assert_eq!((sent, asked), (5, 5));
    assert!(times[0] <= 3 && times.windows(2).all(|w| w[1] - w[0] >= 30), "{times:?}");
    assert!(times[4] - times[3] >= 120, "the gap grows: {times:?}");
}

#[test]
fn no_update_while_the_agent_is_mid_sentence_or_the_user_is_being_asked() {
    let mut s = Sim::new();
    s.prompt("write an essay");
    s.agent("Once");
    for i in 0..100 {
        if let Some(TranscriptItem::Assistant { text, .. }) = s.items.last_mut() {
            text.push_str(" upon a time there was");
        }
        assert!(s.until(f64::from(i) * 0.5, BUSY).is_empty(), "still writing the reply");
    }
    let mut s = Sim::new();
    s.prompt("deploy it");
    s.agent("I need permission to run the deploy script.");
    s.tool();
    assert!(s.until(60.0, BLOCKED).is_empty());
    // Time spent waiting on the user doesn't count as slow work.
    assert!(s.until(65.0, BUSY).is_empty());
    assert_eq!(s.until(67.0, BUSY).len(), 1);
}

#[test]
fn nothing_stale_is_shown_after_the_turn_ends_or_is_stopped() {
    let slow = || {
        let mut s = Sim::new();
        s.prompt("check the logs");
        s.agent("I'm going through yesterday's worker logs first.");
        s.tool();
        let mut asks = s.until(1.0, BUSY);
        (s, asks.remove(0))
    };
    // Finished while an update was in flight.
    let (mut s, mut ask) = slow();
    s.agent("Nothing unusual in the logs.");
    s.end(Ending::Done);
    assert!(ask.cancel.try_recv().is_err_and(|e| e == oneshot::error::TryRecvError::Closed), "call cancelled");
    assert!(!s.reply(ask.id, "I'm reading yesterday's logs."));
    // Stopped by the user.
    let (mut s, ask) = slow();
    s.c.hush();
    assert!(!s.reply(ask.id, "I'm reading yesterday's logs."));
    s.agent("One more finding that is certainly long enough to report on.");
    assert!(s.until(200.0, BUSY).is_empty(), "quiet while stopping");
    assert!(s.end(Ending::Cancelled).is_empty());
    assert_eq!(s.shown(), ["you: check the logs", "note: Stopped."]);
    // An approval appeared.
    let (mut s, ask) = slow();
    s.until(8.0, BLOCKED);
    assert!(!s.reply(ask.id, "I'm reading yesterday's logs."));
    // A new session.
    let (mut s, ask) = slow();
    s.items.clear();
    s.until(8.0, IDLE);
    assert!(!s.reply(ask.id, "I'm reading yesterday's logs."));
    assert!(s.shown().is_empty());
}

#[test]
fn a_failing_presenter_falls_back_to_the_agents_words() {
    let mut s = Sim::new();
    for round in 0..2 {
        s.prompt("go");
        s.agent(&long_reply());
        let asks = s.end(Ending::Done);
        assert_eq!(asks.len(), 1, "round {round}");
        s.fail(asks[0].id);
        assert_eq!(s.shown().last().unwrap(), &format!("it: {}", long_reply().trim()));
    }
    assert_eq!(s.c.last_failure(), Some("model_not_found"));
    // Two failures in a row: stop paying the timeout for a while, then try again.
    s.prompt("go");
    s.agent(&long_reply());
    assert!(s.end(Ending::Done).is_empty());
    assert!(s.shown().last().unwrap().starts_with("it: The build failed"));
    s.now += FAILURE_PAUSE;
    s.prompt("go");
    s.agent(&long_reply());
    let asks = s.end(Ending::Done);
    assert_eq!(asks.len(), 1);
    // A reply that isn't supported by the source is treated the same way.
    s.reply(asks[0].id, "The build failed with 37 errors.");
    assert_eq!(s.shown().last().unwrap(), &format!("it: {}", long_reply().trim()));
}

#[test]
fn a_reply_keeps_its_place_when_the_user_moves_on() {
    let mut s = Sim::new();
    s.prompt("first");
    s.agent(&long_reply());
    let ask = s.end(Ending::Done).remove(0);
    s.prompt("second");
    s.until(0.5, BUSY);
    assert_eq!(s.shown(), ["you: first", "it: ", "you: second"]);
    assert!(s.reply(ask.id, "The build failed at the linker."));
    assert_eq!(s.shown(), ["you: first", "it: The build failed at the linker.", "you: second"]);
}

#[test]
fn errors_and_unfinished_turns_are_plain_about_it() {
    let mut s = Sim::new();
    s.prompt("go");
    s.agent("Halfway through the rename of");
    s.items.push(TranscriptItem::System { text: "Error: quota".into(), level: NoticeLevel::Error });
    s.end(Ending::from(&StopReason::Error));
    assert_eq!(
        s.shown()[1..],
        [
            "note: Error: quota",
            "note: This stopped before it finished. The last thing written was:",
            "it: Halfway through the rename of"
        ]
    );
    // The provider died without a completion event.
    s.prompt("again");
    s.agent("Partial");
    s.until(1.0, IDLE);
    assert_eq!(s.shown().last().unwrap(), "it: Partial");
    // Work with nothing written at the end.
    s.prompt("tidy up");
    s.tool();
    s.end(Ending::Done);
    assert!(s.shown().last().unwrap().starts_with("note: Finished without a written reply"));
}

#[test]
fn provider_initiated_runs_speak_only_when_they_have_something() {
    let mut s = Sim::new();
    s.c.begin(&s.items, None, s.now);
    s.tool();
    assert!(s.until(60.0, BUSY).is_empty(), "no interim messages for a monitor wake");
    s.end(Ending::Done);
    assert!(s.shown().is_empty());
    s.c.begin(&s.items, None, s.now);
    s.agent("CI is green.");
    s.end(Ending::Done);
    // Overtaken by the user before it completed.
    s.c.begin(&s.items, None, s.now);
    s.agent("The deploy finished.");
    s.prompt("thanks");
    s.until(61.0, BUSY);
    assert_eq!(s.shown(), ["it: CI is green.", "it: The deploy finished.", "you: thanks"]);
}

#[test]
fn turning_it_on_later_keeps_each_turns_last_reply() {
    let mut s = Sim::new();
    s.prompt("one");
    s.agent("Checking.");
    s.tool();
    s.agent("Answer one.");
    s.prompt("two");
    s.agent("Working on two, reading the config now.");
    let c = Conversation::new(ConversationConfig::default(), s.c.presenter.clone(), &s.items, BUSY, s.now);
    s.c = c;
    assert_eq!(s.shown(), ["you: one", "it: Answer one.", "you: two"]);
    s.agent("Answer two.");
    s.end(Ending::Done);
    assert_eq!(s.shown().last().unwrap(), "it: Answer two.");
}
