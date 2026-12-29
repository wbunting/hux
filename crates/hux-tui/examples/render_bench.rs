//! Time transcript rendering against a real session.
//!
//! `cargo run --release -p hux-tui --example render_bench -- <sessions.db copy> <session id> [WxH]`
//!
//! Restoring settles interrupted turns in the database, so pass a copy
//! (`sqlite3 sessions.db ".backup copy.db"`), never the live store.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hux_core::{ApprovalMode, SessionStore};
use hux_tui::app::AppState;
use hux_tui::render::draw_ui;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn main() {
    let mut args = std::env::args().skip(1);
    let db = PathBuf::from(args.next().expect("sessions.db copy"));
    let session = args.next().expect("session id");
    let (w, h) = args
        .next()
        .and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((160u16, 48u16));

    let store = SessionStore::open(&db).expect("open store");
    let started = Instant::now();
    let (items, _) = hux_tui::journal::restore_transcript(&store, &session).expect("restore");
    let mut state = AppState::new("pi".into(), None, ApprovalMode::default(), session);
    state.items.extend(items);
    println!(
        "restored {} items in {:?}",
        state.items.len(),
        started.elapsed()
    );

    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
    let mut draw = |state: &mut AppState| {
        let t = Instant::now();
        terminal.draw(|frame| draw_ui(frame, state)).expect("draw");
        t.elapsed()
    };

    println!("first draw: {:?}", draw(&mut state));
    let idle: Vec<Duration> = (0..10).map(|_| draw(&mut state)).collect();
    report("idle redraw", &idle);
    let typing: Vec<Duration> = "hello world"
        .chars()
        .map(|c| {
            state.editor.insert_char(c);
            draw(&mut state)
        })
        .collect();
    report("keystroke", &typing);
    let streaming: Vec<Duration> = (0..10)
        .map(|i| {
            state.append_text_delta(&format!("streamed token {i} with some **markdown** "));
            draw(&mut state)
        })
        .collect();
    report("stream delta", &streaming);
}

fn report(label: &str, samples: &[Duration]) {
    let mut sorted = samples.to_vec();
    sorted.sort();
    println!(
        "{label:>13}: median {:?}  max {:?}  (n={})",
        sorted[sorted.len() / 2],
        sorted[sorted.len() - 1],
        sorted.len()
    );
}
