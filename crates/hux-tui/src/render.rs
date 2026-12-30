//! Pi-fidelity borderless Ratatui renderer.
//!
//! Faithfully reproduces Pi's vertical document aesthetic:
//! - No top header bar or outer box borders around the transcript or editor
//! - Full-width tinted panels for user messages (`userMessageBg`) and tool calls (`toolPendingBg`/`toolSuccessBg`/`toolErrorBg`)
//! - Collapsible thinking blocks (`Ctrl+T`) and tool outputs (`Ctrl+O`)
//! - Multiline editor framed solely by top & bottom horizontal rules colored by thinking level (or `bashMode` on `!`)
//! - Inline autocomplete directly below the editor's bottom rule
//! - Inline rule-bounded interactive selectors (`/model`, `/thinking`, `/provider`, `/resume`, `/settings`, `/theme`, `/mcp`)
//! - Clean 2-line Pi footer: `<cwd> (<branch>)` + left token telemetry / right `(<provider>) <model> • <thinking>`

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hux_core::{AgentMessageSender, ApprovalRequest, ImageAttachment, ToolCallStatus, UiDialogKind};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::Value;

use crate::app::{AppState, NoticeLevel, PendingUiDialog, SubagentEntry, TranscriptItem};
use crate::images::{
    CellMetrics, FileStamp, ImageCache, ImagePlacement, MAX_IMAGE_HEIGHT_ROWS,
    compute_image_geometry, file_stamp,
    extract_image_paths_from_text, extract_markdown_image_paths, extract_tool_input_image_path,
};
use crate::markdown::{render_markdown_themed, render_table};
use crate::menu::{
    AutocompleteState, FilteredItem, PICKER_MAX_VISIBLE, PickerKind, PickerState,
    format_token_count,
};
use crate::selection::{
    ScreenSnapshot, apply_selection_highlight, render_copied_badge,
};
use crate::theme::UiTheme;

/// Render the full Pi-fidelity TUI frame.
pub fn draw_ui(frame: &mut Frame<'_>, state: &mut AppState) {
    state.frame_images.clear();
    state.frame_images_cells_dirty = false;
    let mut area = frame.area();
    if let Some(max_width) = state.zen_width {
        let width = area.width.min(max_width.max(40));
        area.x += (area.width - width) / 2;
        area.width = width;
    }
    if area.height < 5 || area.width < 12 {
        return;
    }
    let t = &state.theme;
    let total_w = usize::from(area.width);

    // 1. Extension widgets above/below editor (parse ANSI SGR into real Ratatui spans so column widths stay exact!)
    let above_lines: Vec<Line<'static>> = state
        .above_widgets
        .values()
        .flatten()
        .map(|l| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(parse_ansi_spans(l, t.muted));
            Line::from(spans)
        })
        .collect();
    let below_lines: Vec<Line<'static>> = state
        .below_widgets
        .values()
        .flatten()
        .map(|l| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(parse_ansi_spans(l, t.muted));
            Line::from(spans)
        })
        .collect();

    // Streaming / queued / transient notice lines directly above the editor
    let mut pre_editor_lines: Vec<Line<'static>> = Vec::new();
    if state.streaming || state.running_bash || state.presenting() {
        let spinner_frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let frame_ch = spinner_frames[state.spinner_tick % spinner_frames.len()];
        let label = if state.running_bash {
            "Running command..."
        } else {
            "Working..."
        };
        let mut spans = vec![
            Span::styled(format!(" {frame_ch} "), Style::default().fg(t.accent)),
            Span::styled(label, Style::default().fg(t.muted)),
        ];
        if state.streaming || state.running_bash {
            spans.push(Span::styled(" (esc to interrupt)", Style::default().fg(t.dim)));
        }
        pre_editor_lines.push(Line::from(spans));
    }
    for msg in &state.queued_steering {
        pre_editor_lines.push(Line::from(vec![
            Span::styled(" Steering: ", Style::default().fg(t.warning)),
            Span::styled(
                truncate_chars(msg, total_w.saturating_sub(14)),
                Style::default().fg(t.muted),
            ),
        ]));
    }
    for msg in &state.queued_followups {
        pre_editor_lines.push(Line::from(vec![
            Span::styled(" Follow-up: ", Style::default().fg(t.accent)),
            Span::styled(
                truncate_chars(&msg.label(), total_w.saturating_sub(15)),
                Style::default().fg(t.muted),
            ),
        ]));
    }
    for msg in &state.queued_agent_messages {
        let sender = msg.from.badge_label();
        let prefix = format!(" Agent queued ({sender}): ");
        let prefix_w = prefix.chars().count();
        pre_editor_lines.push(Line::from(vec![
            Span::styled(prefix, Style::default().fg(t.accent).add_modifier(Modifier::BOLD)),
            Span::styled(
                truncate_chars(&msg.body, total_w.saturating_sub(prefix_w + 2)),
                Style::default().fg(t.muted),
            ),
        ]));
    }
    if !state.queued_steering.is_empty() || !state.queued_followups.is_empty() {
        pre_editor_lines.push(Line::from(Span::styled(
            "   alt+up to edit queued messages",
            Style::default().fg(t.dim),
        )));
    }
    if !state.subagents.is_empty() {
        let mut spans = vec![
            Span::styled(" ↳ ", Style::default().fg(t.accent)),
            Span::styled(
                format!("subagents ({}): ", state.subagents.len()),
                Style::default().fg(t.dim),
            ),
        ];
        for (i, sub) in state.subagents.iter().take(4).enumerate() {
            if i > 0 {
                spans.push(Span::styled(" · ", Style::default().fg(t.dim)));
            }
            let (dot, dot_color) = match sub.status.as_str() {
                "working" | "running" => ("●", t.warning),
                "done" => ("✓", t.success),
                "blocked" | "error" => ("!", t.error),
                _ => ("○", t.dim),
            };
            spans.push(Span::styled(format!("{dot} "), Style::default().fg(dot_color)));
            if let Some(prov) = sub.provider.as_deref().filter(|s| !s.is_empty()) {
                let pm = match sub.model.as_deref().filter(|s| !s.is_empty()) {
                    Some(m) => format!("{prov}/{m}"),
                    None => prov.to_owned(),
                };
                spans.push(Span::styled(format!("[{pm}] "), Style::default().fg(t.accent)));
            }
            spans.push(Span::styled(
                truncate_chars(&sub.title, 28),
                Style::default().fg(t.text),
            ));
        }
        if state.subagents.len() > 4 {
            spans.push(Span::styled(
                format!(" +{} more", state.subagents.len() - 4),
                Style::default().fg(t.dim),
            ));
        }
        pre_editor_lines.push(Line::from(spans));
    }
    if let Some(ref notice) = state.transient_notice {
        pre_editor_lines.push(Line::from(Span::styled(
            format!(" {notice}"),
            Style::default().fg(t.dim),
        )));
    }
    pre_editor_lines.extend(above_lines);

    // Footer height: 2 standard Pi lines + 1 optional line if extension status badges exist.
    let has_status_badges = !state.status_badges.is_empty();
    let footer_h: u16 = 2 + u16::from(has_status_badges);

    // Compute interactive bottom panel height (inline dialog, inline approval, inline selector, or multiline editor + autocomplete)
    let has_inline_approval = state.pending_approval.is_some();
    let has_inline_dialog = state.pending_dialog.is_some();
    let has_picker = state.picker.is_some();

    let pad_x = state.editor_padding_x.min(6);
    let editor_content_w = total_w.saturating_sub(pad_x * 2).max(1);
    let (editor_rows, cursor_row, cursor_col) = state.editor.visual_lines(editor_content_w);
    let visible_editor_rows = editor_rows.len().clamp(1, 8) as u16;
    let editor_h = visible_editor_rows + 2; // top rule + text lines + bottom rule

    let pre_h = (pre_editor_lines.len() as u16).min(6);

    let (transcript_area, pre_area, main_panel_area, menu_area, below_area, footer_area) =
        if let Some(ref req) = state.pending_approval {
            let panel_h = approval_panel_height(req, area.height);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(panel_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (chunks[0], None, chunks[1], None, None, chunks[2])
        } else if let Some(ref dlg) = state.pending_dialog {
            let panel_h = dialog_panel_height(dlg, area.height);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(panel_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (chunks[0], None, chunks[1], None, None, chunks[2])
        } else if let Some(ref picker) = state.picker {
            let max_picker = area.height.saturating_sub(footer_h + 3);
            let panel_h = picker_panel_height(picker, max_picker);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(panel_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (chunks[0], None, chunks[1], None, None, chunks[2])
        } else if state.autocomplete.is_visible() {
            let avail_menu = area
                .height
                .saturating_sub(footer_h + editor_h + pre_h + 3);
            let max_rows = state
                .autocomplete_max_items
                .min(usize::from(avail_menu.saturating_sub(1)));
            let vis_rows = if avail_menu >= 2 {
                state.autocomplete.items.len().min(max_rows)
            } else {
                0
            };
            let menu_h = if vis_rows > 0 {
                vis_rows as u16 + 1
            } else {
                0
            };
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(pre_h),
                    Constraint::Length(editor_h),
                    Constraint::Length(menu_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (
                chunks[0],
                (pre_h > 0).then_some(chunks[1]),
                chunks[2],
                (menu_h > 0).then_some(chunks[3]),
                None,
                chunks[4],
            )
        } else {
            let below_h = (below_lines.len() as u16).min(5);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(pre_h),
                    Constraint::Length(editor_h),
                    Constraint::Length(below_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (
                chunks[0],
                (pre_h > 0).then_some(chunks[1]),
                chunks[2],
                None,
                (below_h > 0).then_some(chunks[3]),
                chunks[4],
            )
        };

    // 2. Render Borderless Transcript (top-aligned when short, scrolled to bottom when tall — just like Pi!)
    if let Some(mut conversation) = state.conversation.take_if(|c| !c.show_full) {
        conversation.swap(&mut state.items, &mut state.transcript_layout);
        render_transcript(frame, transcript_area, state);
        conversation.swap(&mut state.items, &mut state.transcript_layout);
        state.conversation = Some(conversation);
    } else {
        render_transcript(frame, transcript_area, state);
    }

    let t = &state.theme;

    // 3. Render Pre-Editor Status / Widgets
    if let Some(p_area) = pre_area {
        frame.render_widget(Paragraph::new(pre_editor_lines), p_area);
    }

    // 4. Render Main Bottom Panel (Inline Approval, Extension Dialog, Selector, or Multiline Pi Editor)
    if has_inline_approval
        && let Some(ref req) = state.pending_approval
    {
        render_inline_approval(frame, main_panel_area, req, state.approval_selected, t);
    } else if has_inline_dialog
        && let Some(ref dlg) = state.pending_dialog
    {
        render_inline_dialog(frame, main_panel_area, dlg, t);
    } else if has_picker
        && let Some(ref picker) = state.picker
    {
        render_picker(frame, main_panel_area, picker, t);
    } else {
        render_editor(
            frame,
            main_panel_area,
            state,
            &editor_rows,
            cursor_row,
            cursor_col,
            pad_x,
        );
        if let Some(m_area) = menu_area {
            render_inline_autocomplete(frame, m_area, &state.autocomplete, pad_x, t);
        }
    }

    // 5. Render Below-Editor Extension Widgets
    if let Some(b_area) = below_area {
        frame.render_widget(Paragraph::new(below_lines), b_area);
    }

    // 6. Render Pi 2-Line Footer (+ optional status badge line)
    render_footer(frame, footer_area, state);

    // 7. Detect if Ratatui rewrote any cells covered by visible inline images so Kitty can re-place.
    let copied_visible = state.is_copied_badge_visible(Instant::now());
    let selection_touches_image = state.selection.is_some_and(|sel| {
        sel.is_visible()
            && state.frame_images.iter().any(|img| {
                rects_intersect(img.screen_rect, sel.bounds)
            })
    });
    state.frame_images_cells_dirty = state.screen.area != area
        || selection_touches_image
        || copied_visible
        || placements_buffer_changed(&state.screen.buffer, frame.buffer_mut(), &state.frame_images);

    // Raw control characters (`\r`, `\x1b`, `\b`, …) would move the real
    // terminal cursor while Ratatui believes it painted ordinary cells, leaving
    // stray text outside the transcript (e.g. at column 0 beside the Zen column)
    // that later diffs never erase. Scrub any that slipped past the renderers.
    scrub_control_cells(frame.buffer_mut());

    // 8. Snapshot clean rendered screen for click-and-drag text extraction, then apply overlays.
    let badge_text_color = state.theme.text;
    let has_composer = !has_inline_approval && !has_inline_dialog && !has_picker;
    state.screen = ScreenSnapshot {
        area,
        transcript_outer: transcript_area,
        transcript_inner: transcript_area,
        composer_outer: has_composer.then_some(main_panel_area),
        composer_inner: has_composer.then_some(main_panel_area),
        modal_outer: None,
        modal_inner: None,
        buffer: frame.buffer_mut().clone(),
    };

    if let Some(sel) = state.selection {
        apply_selection_highlight(frame.buffer_mut(), &sel);
    }
    if copied_visible {
        render_copied_badge(frame.buffer_mut(), area, badge_text_color);
    }
}

#[derive(Clone)]
struct LogicalImageBlock {
    cache_key: String,
    start_line: usize,
    total_rows: u16,
    cols: u16,
    x_offset: u16,
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    a.left() < b.right() && a.right() > b.left() && a.top() < b.bottom() && a.bottom() > b.top()
}

fn placements_buffer_changed(prev: &Buffer, cur: &Buffer, placements: &[ImagePlacement]) -> bool {
    let prev_area = *prev.area();
    let cur_area = *cur.area();
    if prev_area != cur_area {
        return true;
    }
    for placement in placements {
        let r = placement.screen_rect;
        for y in r.top()..r.bottom().min(cur_area.bottom()) {
            for x in r.left()..r.right().min(cur_area.right()) {
                if prev[(x, y)] != cur[(x, y)] {
                    return true;
                }
            }
        }
    }
    false
}

/// Settings that shape every transcript item. When any of them differs from
/// the frame that built the cache, every item is laid out again.
#[derive(Clone, PartialEq)]
struct LayoutKey {
    width: usize,
    hide_thinking: bool,
    expand_tools: bool,
    inline_images: bool,
    max_image_cols: u16,
    cell_metrics: CellMetrics,
    theme: UiTheme,
    cwd: PathBuf,
}

/// Wrapped lines of one transcript item, valid for one item revision.
struct CachedItem {
    rev: u64,
    /// Revision of the user prompt a tool block was laid out after: tool
    /// blocks skip images that prompt already showed.
    user_rev: u64,
    lines: Vec<Line<'static>>,
    /// Image blocks with `start_line` relative to this item.
    images: Vec<LogicalImageBlock>,
    /// Image paths shown by a user prompt, for the tool blocks that follow it.
    user_image_paths: Option<Arc<HashSet<PathBuf>>>,
    /// Image files can appear or change on disk without the item changing,
    /// so a layout that looked one up is checked again after this instant.
    recheck_at: Option<Instant>,
    /// Image files this layout looked up and their stamps at the time. The
    /// layout is only redone when one of them changes, so rechecks of an
    /// unchanged transcript cost a `stat` per file instead of a decode.
    image_files: Vec<(PathBuf, Option<FileStamp>)>,
}

/// How often a layout that looked up an image file on disk is redone.
const IMAGE_FILE_RECHECK: Duration = Duration::from_secs(1);

/// Per-item transcript layouts reused across frames.
///
/// Laying out the whole transcript (Markdown parsing, wrapping, tool blocks)
/// on every frame made each draw cost time proportional to the session
/// length. Items are laid out again only when their revision in
/// [`crate::app::Transcript`] or a [`LayoutKey`] setting changes.
#[derive(Default)]
pub struct TranscriptLayoutCache {
    key: Option<LayoutKey>,
    entries: Vec<Option<CachedItem>>,
}

struct ItemLayoutContext<'a> {
    width: usize,
    t: &'a UiTheme,
    cwd: &'a Path,
    hide_thinking: bool,
    expand_tools: bool,
    inline_images_active: bool,
    cell_metrics: CellMetrics,
    max_image_cols: u16,
}

fn layout_item(
    item: &TranscriptItem,
    ctx: &ItemLayoutContext<'_>,
    image_cache: &mut ImageCache,
    last_user_image_paths: &HashSet<PathBuf>,
    rev: u64,
    user_rev: u64,
    now: Instant,
) -> CachedItem {
    let ItemLayoutContext {
        width,
        t,
        cwd,
        hide_thinking,
        expand_tools,
        inline_images_active,
        cell_metrics,
        max_image_cols,
    } = *ctx;
    drop(image_cache.take_path_lookups());
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut logical_images: Vec<LogicalImageBlock> = Vec::new();
    let mut user_image_paths = None;

    match item {
        TranscriptItem::User { text } => {
            lines.extend(render_user_block(text, width, t));
            lines.push(Line::from(""));

            let mut shown = HashSet::new();
            if inline_images_active {
                for path in extract_image_paths_from_text(text, cwd) {
                    if let Some(img) = image_cache.load_path(&path) {
                        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
                        shown.insert(canonical);
                        push_inline_image_block(
                            &mut lines,
                            &mut logical_images,
                            &img.cache_key,
                            img.orig_width,
                            img.orig_height,
                            cell_metrics,
                            max_image_cols,
                            width,
                            None,
                        );
                        lines.push(Line::from(""));
                    }
                }
            }
            user_image_paths = Some(Arc::new(shown));
        }
        TranscriptItem::AgentMessage { from, text } => {
            lines.extend(render_agent_message_block(from, text, width, t));
            lines.push(Line::from(""));
        }
        TranscriptItem::Subagent(sub) => {
            lines.extend(render_subagent_block(sub, width, t));
            lines.push(Line::from(""));
        }
        TranscriptItem::Assistant { thinking, text, .. } => {
            if !thinking.trim().is_empty() {
                if hide_thinking {
                    lines.push(Line::from(Span::styled(
                        " Thinking...",
                        Style::default()
                            .fg(t.thinking_text)
                            .add_modifier(Modifier::ITALIC),
                    )));
                    lines.push(Line::from(""));
                } else {
                    for raw in thinking.trim().lines() {
                        for wrapped in wrap_plain(raw, width.saturating_sub(2).max(1)) {
                            lines.push(Line::from(Span::styled(
                                format!(" {wrapped}"),
                                Style::default()
                                    .fg(t.thinking_text)
                                    .add_modifier(Modifier::ITALIC),
                            )));
                        }
                    }
                    lines.push(Line::from(""));
                }
            }
            if !text.is_empty() {
                render_markdown_with_images(
                    text,
                    width,
                    t,
                    cwd,
                    inline_images_active,
                    cell_metrics,
                    max_image_cols,
                    image_cache,
                    &mut lines,
                    &mut logical_images,
                );
                lines.push(Line::from(""));
            }
        }
        TranscriptItem::Tool {
            title,
            kind,
            status,
            input,
            output,
            images,
            ..
        } => {
            render_tool_block_with_images(
                title,
                kind.as_deref(),
                *status,
                input.as_ref(),
                output.as_deref(),
                images,
                expand_tools,
                width,
                t,
                cwd,
                inline_images_active,
                cell_metrics,
                max_image_cols,
                last_user_image_paths,
                image_cache,
                &mut lines,
                &mut logical_images,
            );
            lines.push(Line::from(""));
        }
        TranscriptItem::Bash {
            command,
            output,
            exit_code,
            excluded_from_context,
        } => {
            lines.extend(render_bash_block(
                command,
                output,
                *exit_code,
                *excluded_from_context,
                width,
                t,
            ));
            lines.push(Line::from(""));
        }
        TranscriptItem::HotkeysTable => {
            lines.extend(render_hotkeys_table(t));
            lines.push(Line::from(""));
        }
        TranscriptItem::System { text, level } => {
            let color = match level {
                NoticeLevel::Error => t.error,
                NoticeLevel::Warning => t.warning,
                NoticeLevel::Info => t.text,
                NoticeLevel::Muted => t.muted,
            };
            for raw in text.lines() {
                for wrapped in wrap_plain(raw, width.saturating_sub(2).max(1)) {
                    lines.push(Line::from(Span::styled(
                        format!(" {wrapped}"),
                        Style::default().fg(color),
                    )));
                }
            }
            lines.push(Line::from(""));
        }
    }

    let image_files = image_cache.take_path_lookups();
    CachedItem {
        rev,
        user_rev,
        lines,
        images: logical_images,
        user_image_paths,
        recheck_at: (!image_files.is_empty()).then(|| now + IMAGE_FILE_RECHECK),
        image_files,
    }
}

impl TranscriptLayoutCache {
    /// Bring every entry up to date with `items`, laying out only the items
    /// that changed (or whose image files are due for a recheck).
    fn refresh(
        &mut self,
        items: &crate::app::Transcript,
        ctx: &ItemLayoutContext<'_>,
        image_cache: &mut ImageCache,
        now: Instant,
    ) {
        self.entries.truncate(items.len());
        self.entries.resize_with(items.len(), || None);
        let revs = items.revisions();
        let mut user_paths: Arc<HashSet<PathBuf>> = Arc::default();
        let mut user_rev = 0;
        for (index, item) in items.iter().enumerate() {
            let dep = if matches!(item, TranscriptItem::Tool { .. }) {
                user_rev
            } else {
                0
            };
            let slot = &mut self.entries[index];
            let fresh = slot.as_mut().is_some_and(|entry| {
                if entry.rev != revs[index] || entry.user_rev != dep {
                    return false;
                }
                match entry.recheck_at {
                    Some(at) if now >= at => {
                        let unchanged = entry
                            .image_files
                            .iter()
                            .all(|(path, stamp)| file_stamp(path) == *stamp);
                        if unchanged {
                            entry.recheck_at = Some(now + IMAGE_FILE_RECHECK);
                        }
                        unchanged
                    }
                    _ => true,
                }
            });
            if !fresh {
                *slot = Some(layout_item(
                    item,
                    ctx,
                    image_cache,
                    &user_paths,
                    revs[index],
                    dep,
                    now,
                ));
            }
            if let Some(paths) = slot.as_ref().and_then(|e| e.user_image_paths.as_ref()) {
                user_paths = Arc::clone(paths);
                user_rev = revs[index];
            }
        }
    }

    fn total_lines(&self) -> usize {
        self.entries.iter().flatten().map(|e| e.lines.len()).sum()
    }

    /// Visit each entry with its first line's index (after `header` lines).
    fn with_offsets(&self, header: usize) -> impl Iterator<Item = (usize, usize, &CachedItem)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, e)| e.as_ref().map(|e| (index, e)))
            .scan(header, |offset, (index, entry)| {
                let start = *offset;
                *offset += entry.lines.len();
                Some((index, start, entry))
            })
    }
}

/// Build and render the borderless Pi transcript viewport.
fn render_transcript(frame: &mut Frame<'_>, area: Rect, state: &mut AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = usize::from(area.width);
    let mut header: Vec<Line<'static>> = Vec::new();

    if state.items.is_empty() && !state.quiet_startup {
        header.extend(build_startup_banner(state, width));
    } else if !state.items.is_empty() {
        // Subtle 1-line top breathing room matching Pi's transcript layout.
        header.push(Line::from(""));
    }

    let inline_images_active = state.show_images && state.image_protocol.is_supported();
    let max_image_cols = state
        .image_width_cells
        .min((width.saturating_sub(2).max(1)) as u16);
    let view_h = usize::from(area.height);
    let now = Instant::now();
    let header_len = header.len();

    let mut logical_images: Vec<LogicalImageBlock> = Vec::new();
    let (scroll_y, view_end, visible) = {
        let AppState {
            items,
            image_cache,
            transcript_layout: cache,
            theme: t,
            cwd,
            hide_thinking,
            expand_tools,
            cell_metrics,
            scroll_from_bottom,
            ..
        } = state;
        let key = LayoutKey {
            width,
            hide_thinking: *hide_thinking,
            expand_tools: *expand_tools,
            inline_images: inline_images_active,
            max_image_cols,
            cell_metrics: *cell_metrics,
            theme: t.clone(),
            cwd: cwd.clone(),
        };
        if cache.key.as_ref() != Some(&key) {
            cache.entries.clear();
            cache.key = Some(key);
        }
        let ctx = ItemLayoutContext {
            width,
            t,
            cwd,
            hide_thinking: *hide_thinking,
            expand_tools: *expand_tools,
            inline_images_active,
            cell_metrics: *cell_metrics,
            max_image_cols,
        };

        let mut scroll_y;
        let mut view_end;
        // The image cache is bounded, so a visible image laid out in an
        // earlier frame may have been evicted since. Lay its item out again,
        // which reloads the image, then recompute the viewport.
        let mut rechecked = false;
        loop {
            cache.refresh(items, &ctx, image_cache, now);
            let total_lines = header_len + cache.total_lines();
            let max_scroll = total_lines.saturating_sub(view_h);
            scroll_y = max_scroll.saturating_sub(usize::from(*scroll_from_bottom));
            view_end = scroll_y + view_h;
            if rechecked || !inline_images_active {
                break;
            }
            rechecked = true;
            let evicted: Vec<usize> = cache
                .with_offsets(header_len)
                .filter(|(_, start, entry)| {
                    *start < view_end
                        && start + entry.lines.len() > scroll_y
                        && entry
                            .images
                            .iter()
                            .any(|img| image_cache.get(&img.cache_key).is_none())
                })
                .map(|(index, _, _)| index)
                .collect();
            if evicted.is_empty() {
                break;
            }
            for index in evicted {
                cache.entries[index] = None;
            }
        }

        // Copy out only the visible lines and their image blocks.
        let mut visible: Vec<Line<'static>> = Vec::with_capacity(view_h);
        visible.extend(header.into_iter().skip(scroll_y).take(view_h));
        for (_, start, entry) in cache.with_offsets(header_len) {
            let end = start + entry.lines.len();
            if end <= scroll_y {
                continue;
            }
            if start >= view_end {
                break;
            }
            let from = scroll_y.saturating_sub(start);
            let to = (view_end - start).min(entry.lines.len());
            visible.extend(entry.lines[from..to].iter().cloned());
            logical_images.extend(entry.images.iter().map(|img| LogicalImageBlock {
                start_line: start + img.start_line,
                ..img.clone()
            }));
        }
        (scroll_y, view_end, visible)
    };

    let t = &state.theme;

    let scroll_badge_rect = if state.scroll_from_bottom > 0 && area.width >= 24 {
        let badge = format!(" ↑ {} lines (Ctrl+End) ", state.scroll_from_bottom);
        let bw = badge.chars().count() as u16;
        (bw < area.width).then(|| Rect::new(area.x + area.width - bw, area.y, bw, 1))
    } else {
        None
    };

    // Map logical image blocks to exact visible screen placements inside `area`.
    for block in logical_images {
        let block_start = block.start_line;
        let block_end = block_start + usize::from(block.total_rows);
        if block_end <= scroll_y || block_start >= view_end {
            continue;
        }
        let vis_start = block_start.max(scroll_y);
        let vis_end = block_end.min(view_end);
        let mut crop_top_rows = (vis_start - block_start) as u16;
        let crop_bottom_rows = (block_end - vis_end) as u16;
        let mut screen_y = area.y + (vis_start - scroll_y) as u16;
        let mut screen_h = (vis_end - vis_start) as u16;
        let screen_x = area.x + block.x_offset;
        let max_w = area.right().saturating_sub(screen_x);
        let cols = block.cols.min(max_w);
        if cols == 0 || screen_h == 0 {
            continue;
        }

        // Keep top-right scroll badge readable if an image would overlap its row & columns.
        if let Some(badge_rect) = scroll_badge_rect
            && screen_y == badge_rect.y
            && screen_x + cols > badge_rect.x
        {
            if screen_h <= 1 {
                continue;
            }
            crop_top_rows += 1;
            screen_y += 1;
            screen_h -= 1;
        }

        state.frame_images.push(ImagePlacement {
            cache_key: block.cache_key,
            screen_rect: Rect::new(screen_x, screen_y, cols, screen_h),
            total_rows: block.total_rows,
            crop_top_rows,
            crop_bottom_rows,
            cols,
        });
    }

    // Render visible transcript lines.
    frame.render_widget(Paragraph::new(visible), area);

    if let Some(badge_rect) = scroll_badge_rect {
        let badge = format!(" ↑ {} lines (Ctrl+End) ", state.scroll_from_bottom);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                badge,
                Style::default().fg(t.muted).bg(t.selected_bg),
            ))),
            badge_rect,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn push_inline_image_block(
    lines: &mut Vec<Line<'static>>,
    logical_images: &mut Vec<LogicalImageBlock>,
    cache_key: &str,
    orig_w: u32,
    orig_h: u32,
    cell_metrics: CellMetrics,
    max_cols: u16,
    width: usize,
    bg: Option<Color>,
) {
    let (cols, rows) = compute_image_geometry(
        orig_w,
        orig_h,
        cell_metrics,
        max_cols,
        MAX_IMAGE_HEIGHT_ROWS,
    );
    let start_line = lines.len();
    for _ in 0..rows {
        if let Some(bg_color) = bg {
            lines.push(padded_bg_line("", width, Style::default().bg(bg_color)));
        } else {
            lines.push(Line::from(""));
        }
    }
    logical_images.push(LogicalImageBlock {
        cache_key: cache_key.to_owned(),
        start_line,
        total_rows: rows,
        cols,
        x_offset: 1,
    });
}

#[allow(clippy::too_many_arguments)]
fn render_markdown_with_images(
    text: &str,
    width: usize,
    t: &UiTheme,
    cwd: &Path,
    inline_images_active: bool,
    cell_metrics: CellMetrics,
    max_image_cols: u16,
    image_cache: &mut ImageCache,
    lines: &mut Vec<Line<'static>>,
    logical_images: &mut Vec<LogicalImageBlock>,
) {
    if !inline_images_active || !text.contains("![") {
        let md_lines = render_markdown_themed(text, t);
        lines.extend(wrap_styled_lines(md_lines, width));
        return;
    }

    let mut segment: Vec<&str> = Vec::new();
    let mut in_code_block = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") {
            in_code_block = !in_code_block;
            segment.push(raw_line);
            continue;
        }
        segment.push(raw_line);
        if !in_code_block && raw_line.contains("![") {
            let paths = extract_markdown_image_paths(raw_line, cwd);
            if !paths.is_empty() {
                let md_chunk = segment.join("\n");
                segment.clear();
                let md_lines = render_markdown_themed(&md_chunk, t);
                lines.extend(wrap_styled_lines(md_lines, width));
                for path in paths {
                    if let Some(img) = image_cache.load_path(&path) {
                        lines.push(Line::from(""));
                        push_inline_image_block(
                            lines,
                            logical_images,
                            &img.cache_key,
                            img.orig_width,
                            img.orig_height,
                            cell_metrics,
                            max_image_cols,
                            width,
                            None,
                        );
                    }
                }
            }
        }
    }

    if !segment.is_empty() {
        let md_chunk = segment.join("\n");
        let md_lines = render_markdown_themed(&md_chunk, t);
        lines.extend(wrap_styled_lines(md_lines, width));
    }
}

fn logo_rows(text: Color) -> [Vec<Span<'static>>; 2] {
    let ink = Style::default().fg(text);
    let cursor = Style::default().fg(Color::Rgb(255, 89, 46));
    [
        vec![Span::styled(" █▄▄█ █  █ ▀▄▀ ", ink)],
        vec![Span::styled(" █  █ █▄▄█ ▄▀▄", ink), Span::styled("▄", cursor)],
    ]
}

/// Build the compact startup banner (hux mark + version + shortcuts + loaded resources).
fn build_startup_banner(state: &AppState, width: usize) -> Vec<Line<'static>> {
    let t = &state.theme;
    let ver = env!("CARGO_PKG_VERSION");
    let [mut logo_top, mut logo_bottom] = logo_rows(t.text);
    logo_top.push(Span::styled(format!("  hux v{ver}"), Style::default().fg(t.dim)));
    let mark_width: usize = logo_bottom.iter().map(Span::width).sum();
    logo_bottom.push(Span::styled(
        truncate_chars(
            "  escape interrupt · ctrl+c/ctrl+d clear/exit · / commands · ! bash · ctrl+o more",
            width.saturating_sub(mark_width),
        ),
        Style::default().fg(t.muted),
    ));
    let mut lines = vec![
        Line::from(""),
        Line::from(logo_top),
        Line::from(logo_bottom),
        Line::from(Span::styled(
            " Press ctrl+o to show full startup help and loaded resources.",
            Style::default().fg(t.dim),
        )),
        Line::from(""),
    ];

    if !state.resources.skill_names.is_empty() {
        lines.push(Line::from(Span::styled(
            "[Skills]",
            Style::default().fg(t.warning),
        )));
        let joined = state.resources.skill_names.join(", ");
        for wrapped in wrap_plain(&joined, width.saturating_sub(3).max(1)) {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(t.muted),
            )));
        }
        lines.push(Line::from(""));
    }

    if state.show_startup_details {
        if !state.resources.prompt_names.is_empty() {
            lines.push(Line::from(Span::styled(
                "[Prompt Templates]",
                Style::default().fg(t.warning),
            )));
            let joined = state
                .resources
                .prompt_names
                .iter()
                .map(|p| format!("/{p}"))
                .collect::<Vec<_>>()
                .join(", ");
            for wrapped in wrap_plain(&joined, width.saturating_sub(3).max(1)) {
                lines.push(Line::from(Span::styled(
                    format!("  {wrapped}"),
                    Style::default().fg(t.muted),
                )));
            }
            lines.push(Line::from(""));
        }

        if !state.resources.mcp_servers.is_empty() {
            lines.push(Line::from(Span::styled(
                "[MCP Bridges]",
                Style::default().fg(t.warning),
            )));
            for (srv, tools) in &state.resources.mcp_servers {
                lines.push(Line::from(Span::styled(
                    format!("  {srv}: {} tool(s)", tools.len()),
                    Style::default().fg(t.muted),
                )));
            }
            lines.push(Line::from(""));
        }

        if !state.cached_providers.is_empty() {
            lines.push(Line::from(Span::styled(
                "[Providers]",
                Style::default().fg(t.warning),
            )));
            let ready: Vec<&str> = state
                .cached_providers
                .iter()
                .filter(|p| p.installed)
                .map(|p| p.name.as_str())
                .collect();
            lines.push(Line::from(Span::styled(
                format!(
                    "  active: {} · installed: {} (/provider to switch, /handoff to transfer)",
                    state.provider,
                    ready.join(", ")
                ),
                Style::default().fg(t.muted),
            )));
            lines.push(Line::from(""));
        }

        lines.extend(render_hotkeys_table(t));
        lines.push(Line::from(""));
    }

    lines
}

/// Render a full-width tinted user message block matching Pi (`userMessageBg` + 1-line top/bottom pad).
fn render_user_block(text: &str, width: usize, t: &UiTheme) -> Vec<Line<'static>> {
    let bg = t.user_message_bg;
    let fg = t.user_message_text;
    let style = Style::default().fg(fg).bg(bg);
    let mut out = Vec::new();
    out.push(padded_bg_line("", width, style));
    let content_w = width.saturating_sub(2).max(1);
    for raw in text.lines() {
        for wrapped in wrap_plain(raw, content_w) {
            out.push(padded_bg_line(&format!(" {wrapped}"), width, style));
        }
    }
    if text.is_empty() {
        out.push(padded_bg_line(" ", width, style));
    }
    out.push(padded_bg_line("", width, style));
    out
}

/// Render an incoming structured agent-to-agent handoff with a distinct sender badge.
fn render_agent_message_block(
    from: &AgentMessageSender,
    text: &str,
    width: usize,
    t: &UiTheme,
) -> Vec<Line<'static>> {
    let bg = t.user_message_bg;
    let fg = t.user_message_text;
    let body_style = Style::default().fg(fg).bg(bg);
    let badge_style = Style::default()
        .fg(t.accent)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let meta_style = Style::default().fg(t.muted).bg(bg);
    let mut out = Vec::new();
    out.push(padded_bg_line("", width, body_style));

    let badge = " ↳ Agent message";
    let sender = format!(" · {}", from.badge_label());
    let badge_len = badge.chars().count();
    let avail_meta = width.saturating_sub(badge_len + 1);
    let trimmed_sender = truncate_chars(&sender, avail_meta);
    let used = badge_len + trimmed_sender.chars().count();
    let pad = width.saturating_sub(used);
    out.push(Line::from(vec![
        Span::styled(badge, badge_style),
        Span::styled(trimmed_sender, meta_style),
        Span::styled(" ".repeat(pad), body_style),
    ]));

    let content_w = width.saturating_sub(2).max(1);
    for raw in text.lines() {
        for wrapped in wrap_plain(raw, content_w) {
            out.push(padded_bg_line(&format!(" {wrapped}"), width, body_style));
        }
    }
    if text.is_empty() {
        out.push(padded_bg_line(" ", width, body_style));
    }
    out.push(padded_bg_line("", width, body_style));
    out
}

/// Render a spawned child subagent card in the transcript.
fn render_subagent_block(sub: &SubagentEntry, width: usize, t: &UiTheme) -> Vec<Line<'static>> {
    let bg = match sub.status.as_str() {
        "working" | "running" => t.tool_pending_bg,
        "done" => t.tool_success_bg,
        "blocked" | "error" => t.tool_error_bg,
        _ => t.tool_pending_bg,
    };
    let bg_style = Style::default().bg(bg);
    let accent_style = Style::default()
        .fg(t.accent)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let title_style = Style::default()
        .fg(t.tool_title)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let meta_style = Style::default().fg(t.muted).bg(bg);
    let (dot, dot_color) = match sub.status.as_str() {
        "working" | "running" => ("●", t.warning),
        "done" => ("✓", t.success),
        "blocked" | "error" => ("!", t.error),
        _ => ("○", t.dim),
    };
    let status_style = Style::default().fg(dot_color).bg(bg);

    let mut out = Vec::new();
    out.push(padded_bg_line("", width, bg_style));

    let prefix = " ↳ subagent  ";
    let status_text = format!("  {dot} {}", sub.status);
    let avail = width.saturating_sub(prefix.chars().count() + status_text.chars().count() + 1);
    let trimmed_title = truncate_chars(&sub.title, avail);
    let used = prefix.chars().count() + trimmed_title.chars().count() + status_text.chars().count();
    let pad = width.saturating_sub(used);
    out.push(Line::from(vec![
        Span::styled(prefix, accent_style),
        Span::styled(trimmed_title, title_style),
        Span::styled(status_text, status_style),
        Span::styled(" ".repeat(pad), bg_style),
    ]));

    let mut meta_parts: Vec<String> = Vec::new();
    match (
        sub.provider.as_deref().filter(|s| !s.is_empty()),
        sub.model.as_deref().filter(|s| !s.is_empty()),
    ) {
        (Some(p), Some(m)) => meta_parts.push(format!("{p}/{m}")),
        (Some(p), None) => meta_parts.push(p.to_owned()),
        (None, Some(m)) => meta_parts.push(m.to_owned()),
        (None, None) => {}
    }
    if !sub.worktree.is_empty() {
        if !sub.branch.is_empty() {
            meta_parts.push(format!("{} ({})", sub.worktree, sub.branch));
        } else {
            meta_parts.push(sub.worktree.clone());
        }
    }
    if !sub.pane_id.is_empty() {
        let short = &sub.pane_id[sub.pane_id.len().saturating_sub(6)..];
        meta_parts.push(format!("pane:{short}"));
    }
    if !meta_parts.is_empty() {
        let meta = format!("   {}", meta_parts.join(" · "));
        out.push(padded_bg_line(&truncate_chars(&meta, width), width, meta_style));
    }

    out.push(padded_bg_line("", width, bg_style));
    out
}

/// Render a Pi-style full-width tinted tool call card (`toolPendingBg` / `toolSuccessBg` / `toolErrorBg`),
/// including any inline images returned by the tool or referenced by image-reading tools.
#[allow(clippy::too_many_arguments)]
fn render_tool_block_with_images(
    title: &str,
    kind: Option<&str>,
    status: ToolCallStatus,
    input: Option<&Value>,
    output: Option<&str>,
    images: &[ImageAttachment],
    expanded: bool,
    width: usize,
    t: &UiTheme,
    cwd: &Path,
    inline_images_active: bool,
    cell_metrics: CellMetrics,
    max_image_cols: u16,
    last_user_image_paths: &HashSet<PathBuf>,
    image_cache: &mut ImageCache,
    lines: &mut Vec<Line<'static>>,
    logical_images: &mut Vec<LogicalImageBlock>,
) {
    let bg = match status {
        ToolCallStatus::Pending | ToolCallStatus::InProgress => t.tool_pending_bg,
        ToolCallStatus::Completed => t.tool_success_bg,
        ToolCallStatus::Failed => t.tool_error_bg,
    };
    let bg_style = Style::default().bg(bg);
    let content_w = width.saturating_sub(2).max(1);

    let (header_spans, is_read_tool) = format_tool_header(title, kind, input, bg, t);
    lines.push(padded_bg_line("", width, bg_style));
    lines.push(padded_bg_spans(header_spans, width, bg));

    if let Some(raw_out) = output
        && !raw_out.trim().is_empty()
    {
        let all_lines: Vec<&str> = raw_out.lines().collect();
        let is_error = status == ToolCallStatus::Failed;

        // Match Pi's default collapsed behavior:
        // - `read`: hidden when collapsed (just shows header like `read Cargo.toml:1-10`), full when expanded (`Ctrl+O`)
        // - `bash` / errors / other tools: up to 5 preview lines when collapsed, full when expanded (`Ctrl+O`)
        let max_preview = if expanded {
            all_lines.len()
        } else if is_read_tool && !is_error {
            0
        } else {
            5
        };

        if max_preview > 0 {
            lines.push(padded_bg_line("", width, bg_style));
            let shown = all_lines.len().min(max_preview);
            for raw_line in &all_lines[..shown] {
                let visible = terminal_visible_line(raw_line);
                let line = visible.as_str();
                let line_fg = if is_error {
                    t.error
                } else if line.starts_with('+') && !line.starts_with("+++") {
                    t.tool_diff_added
                } else if line.starts_with('-') && !line.starts_with("---") {
                    t.tool_diff_removed
                } else {
                    t.tool_output
                };
                for wrapped in wrap_plain(line, content_w) {
                    lines.push(padded_bg_line(
                        &format!(" {wrapped}"),
                        width,
                        Style::default().fg(line_fg).bg(bg),
                    ));
                }
            }
            if all_lines.len() > shown {
                let remaining = all_lines.len() - shown;
                lines.push(padded_bg_line(
                    &format!(" ... ({remaining} more lines, ctrl+o to expand)"),
                    width,
                    Style::default().fg(t.dim).bg(bg),
                ));
            }
        } else if !all_lines.is_empty() && !expanded {
            // Subtle hint only if large, keeping Pi's ultra-clean read card
            if all_lines.len() > 20 {
                lines.push(padded_bg_line(
                    &format!(" ({} lines · ctrl+o to expand)", all_lines.len()),
                    width,
                    Style::default().fg(t.dim).bg(bg),
                ));
            }
        }
    }

    // Check if this tool simply read the exact same image already rendered in the user prompt.
    let tool_input_image = extract_tool_input_image_path(title, kind, input, cwd);
    let already_shown_in_user = !last_user_image_paths.is_empty()
        && tool_input_image.as_ref().is_some_and(|p| {
            let canonical = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            last_user_image_paths.contains(&canonical)
        });

    if !images.is_empty() {
        if already_shown_in_user && !expanded {
            // Avoid rendering the exact same screenshot twice back-to-back right under the user message.
        } else {
            for att in images {
                if let Some(img) = image_cache.load_attachment(att) {
                    lines.push(padded_bg_line("", width, bg_style));
                    if inline_images_active {
                        push_inline_image_block(
                            lines,
                            logical_images,
                            &img.cache_key,
                            img.orig_width,
                            img.orig_height,
                            cell_metrics,
                            max_image_cols,
                            width,
                            Some(bg),
                        );
                    } else {
                        let path = att.path.as_deref().map(Path::new).or(tool_input_image.as_deref());
                        let caption = img.fallback_caption(path, &att.mime_type);
                        for wrapped in wrap_plain(&caption, content_w) {
                            lines.push(padded_bg_line(
                                &format!(" {wrapped}"),
                                width,
                                Style::default().fg(t.dim).bg(bg),
                            ));
                        }
                    }
                } else {
                    lines.push(padded_bg_line(
                        &format!(" [Image: {}]", att.mime_type),
                        width,
                        Style::default().fg(t.dim).bg(bg),
                    ));
                }
            }
        }
    } else if status == ToolCallStatus::Completed
        && inline_images_active
        && (!already_shown_in_user || expanded)
        && let Some(path) = tool_input_image
        && let Some(img) = image_cache.load_path(&path)
    {
        lines.push(padded_bg_line("", width, bg_style));
        push_inline_image_block(
            lines,
            logical_images,
            &img.cache_key,
            img.orig_width,
            img.orig_height,
            cell_metrics,
            max_image_cols,
            width,
            Some(bg),
        );
    }

    lines.push(padded_bg_line("", width, bg_style));
}

/// Format Pi-style tool call header spans (`read path:1-10`, `$ cmd`, `edit path`, `write path`, or generic).
fn format_tool_header(
    title: &str,
    kind: Option<&str>,
    input: Option<&Value>,
    bg: Color,
    t: &UiTheme,
) -> (Vec<Span<'static>>, bool) {
    let tool_key = kind.unwrap_or(title).to_ascii_lowercase();
    let title_style = Style::default()
        .fg(t.tool_title)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let arg_style = Style::default().fg(t.muted).bg(bg);
    let accent_style = Style::default().fg(t.accent).bg(bg);

    match tool_key.as_str() {
        "keel_fork_agent" | "fork_thread" => {
            let title_text = input
                .and_then(|v| v.get("title").and_then(Value::as_str))
                .or_else(|| {
                    input
                        .and_then(|v| v.get("prompt").and_then(Value::as_str))
                        .and_then(|p| p.lines().map(str::trim).find(|l| !l.is_empty()))
                })
                .unwrap_or("subagent");
            let prov = input.and_then(|v| v.get("provider").and_then(Value::as_str));
            let model = input.and_then(|v| v.get("model").and_then(Value::as_str));
            let wt = input
                .and_then(|v| v.get("worktree").and_then(Value::as_str))
                .unwrap_or("isolated");
            let mut spans = vec![
                Span::styled(" ↳ fork ", accent_style.add_modifier(Modifier::BOLD)),
                Span::styled(truncate_chars(title_text, 64), title_style),
            ];
            match (prov, model) {
                (Some(p), Some(m)) => spans.push(Span::styled(format!("  [{p}/{m}]"), arg_style)),
                (Some(p), None) => spans.push(Span::styled(format!("  [{p}]"), arg_style)),
                (None, Some(m)) => spans.push(Span::styled(format!("  [{m}]"), arg_style)),
                (None, None) => {}
            }
            spans.push(Span::styled(format!("  ({wt})"), Style::default().fg(t.dim).bg(bg)));
            (spans, true)
        }
        "bash" | "commandexecution" | "shell" | "run_command" => {
            let cmd = input
                .and_then(|v| {
                    v.get("command")
                        .or_else(|| v.get("cmd"))
                        .and_then(Value::as_str)
                })
                .unwrap_or(title);
            let single = cmd.lines().next().unwrap_or(cmd);
            (
                vec![Span::styled(format!(" $ {single}"), title_style)],
                false,
            )
        }
        "read" | "read_file" | "view_image" | "imageview" => {
            let path = input
                .and_then(|v| {
                    v.get("path")
                        .or_else(|| v.get("file_path"))
                        .and_then(Value::as_str)
                })
                .or_else(|| (tool_key == "imageview").then_some(title))
                .unwrap_or("");
            let range = match (
                input.and_then(|v| v.get("offset").and_then(Value::as_u64)),
                input.and_then(|v| v.get("limit").and_then(Value::as_u64)),
            ) {
                (Some(off), Some(lim)) => format!(":{}-{}", off, off + lim.saturating_sub(1)),
                (Some(off), None) => format!(":{off}-"),
                _ => String::new(),
            };
            let mut spans = vec![Span::styled(" read ", title_style)];
            if !path.is_empty() {
                spans.push(Span::styled(path.to_owned(), arg_style));
            }
            if !range.is_empty() {
                spans.push(Span::styled(range, Style::default().fg(t.warning).bg(bg)));
            }
            (spans, true)
        }
        "edit" | "edit_file" | "write" | "write_file" | "filechange" => {
            let verb = if tool_key.starts_with("write") {
                "write"
            } else {
                "edit"
            };
            let path = input
                .and_then(|v| {
                    v.get("path")
                        .or_else(|| v.get("file_path"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            let mut spans = vec![Span::styled(format!(" {verb} "), title_style)];
            if !path.is_empty() {
                spans.push(Span::styled(path.to_owned(), accent_style));
            } else if title != verb {
                spans.push(Span::styled(title.to_owned(), arg_style));
            }
            (spans, false)
        }
        _ => {
            let mut spans = vec![Span::styled(format!(" {title}"), title_style)];
            if let Some(arg_summary) = compact_tool_args(input) {
                spans.push(Span::styled(format!(" {arg_summary}"), arg_style));
            }
            (spans, false)
        }
    }
}

fn compact_tool_args(input: Option<&Value>) -> Option<String> {
    let obj = input?.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let parts: Vec<String> = obj
        .iter()
        .take(3)
        .filter_map(|(k, v)| match v {
            Value::String(s) => {
                let short = truncate_chars(s.lines().next().unwrap_or(""), 48);
                Some(format!("{k}={short}"))
            }
            Value::Number(n) => Some(format!("{k}={n}")),
            Value::Bool(b) => Some(format!("{k}={b}")),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Render Pi's `!` / `!!` local bash execution block (top/bottom `bashMode` rules + bold `$ cmd` + muted output).
fn render_bash_block(
    command: &str,
    output: &str,
    exit_code: Option<i32>,
    excluded: bool,
    width: usize,
    t: &UiTheme,
) -> Vec<Line<'static>> {
    let rule = "─".repeat(width);
    let rule_style = Style::default().fg(t.bash_mode);
    let mut out = Vec::new();
    out.push(Line::from(Span::styled(rule.clone(), rule_style)));

    let mut hdr = vec![Span::styled(
        format!(" $ {command}"),
        Style::default()
            .fg(t.bash_mode)
            .add_modifier(Modifier::BOLD),
    )];
    if excluded {
        hdr.push(Span::styled(
            "  (excluded from context)",
            Style::default().fg(t.dim),
        ));
    }
    if let Some(code) = exit_code
        && code != 0
    {
        hdr.push(Span::styled(
            format!("  [exit {code}]"),
            Style::default().fg(t.error),
        ));
    }
    out.push(Line::from(hdr));

    if !output.trim().is_empty() {
        out.push(Line::from(""));
        let content_w = width.saturating_sub(2).max(1);
        for raw in output.lines().take(200) {
            for wrapped in wrap_plain(&terminal_visible_line(raw), content_w) {
                out.push(Line::from(Span::styled(
                    format!(" {wrapped}"),
                    Style::default().fg(t.muted),
                )));
            }
        }
    }

    out.push(Line::from(""));
    out.push(Line::from(Span::styled(rule, rule_style)));
    out
}

/// Render Pi's boxed `/hotkeys` reference table.
fn render_hotkeys_table(t: &UiTheme) -> Vec<Line<'static>> {
    let rows: Vec<Vec<String>> = [
        ("Key", "Action"),
        ("Enter", "Submit prompt (or steer while streaming)"),
        ("Shift+Enter / Ctrl+J", "Insert newline"),
        ("Escape", "Abort streaming or running bash command"),
        ("Ctrl+C", "Clear editor (first) / exit (second)"),
        ("Ctrl+D", "Exit (when editor is empty)"),
        ("Shift+Tab", "Cycle thinking level"),
        ("Ctrl+P / Shift+Ctrl+P", "Cycle models"),
        ("Ctrl+L", "Open model selector"),
        ("Ctrl+O", "Toggle tool output expansion"),
        ("Ctrl+T", "Toggle thinking block visibility"),
        ("Ctrl+G", "Edit message in external editor"),
        ("Ctrl+X", "Copy last assistant message"),
        ("Alt+Enter", "Queue follow-up message while streaming"),
        ("Alt+Up", "Restore queued messages to editor"),
        ("PgUp / PgDn", "Scroll transcript (Ctrl+End for bottom)"),
        ("/", "Slash commands (/provider, /handoff, /mcp, /skills, ...)"),
        ("@", "Fuzzy-attach workspace files"),
        ("!", "Run bash command (included in next prompt)"),
        ("!!", "Run bash command (excluded from context)"),
    ]
    .into_iter()
    .map(|(k, v)| vec![k.to_owned(), v.to_owned()])
    .collect();
    render_table(&rows, t)
}

/// Render Pi's horizontal-rule multiline editor (NO box borders, NO title, rule color = thinking level or bashMode).
fn render_editor(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    visual_rows: &[String],
    cursor_row: usize,
    cursor_col: usize,
    pad_x: usize,
) {
    if area.height < 3 || area.width < 4 {
        return;
    }
    let t = &state.theme;
    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let border_color = if state.editor.is_bash_mode() {
        t.bash_mode
    } else {
        t.thinking_border_color(state.thinking_level)
    };
    let rule_style = Style::default().fg(border_color);

    let max_text_rows = usize::from(area.height.saturating_sub(2)).max(1);
    let scroll_row = if cursor_row >= max_text_rows {
        cursor_row + 1 - max_text_rows
    } else {
        0
    };
    let visible_slice = &visual_rows[scroll_row..(scroll_row + max_text_rows).min(visual_rows.len())];
    let left_pad = " ".repeat(pad_x);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));
    lines.push(Line::from(Span::styled(rule.clone(), rule_style)));

    for (idx, row) in visible_slice.iter().enumerate() {
        let abs_row = scroll_row + idx;
        if abs_row == cursor_row {
            // Render Pi's crisp reverse-video fake block cursor right inside the editor line
            let chars: Vec<char> = row.chars().collect();
            let c = cursor_col.min(chars.len());
            let before: String = chars[..c].iter().collect();
            let cursor_ch: String = chars
                .get(c)
                .map_or_else(|| " ".to_owned(), ToString::to_string);
            let after: String = if c < chars.len() {
                chars[c + 1..].iter().collect()
            } else {
                String::new()
            };
            lines.push(Line::from(vec![
                Span::raw(left_pad.clone()),
                Span::styled(before, Style::default().fg(t.text)),
                Span::styled(
                    cursor_ch,
                    Style::default()
                        .fg(t.text)
                        .add_modifier(Modifier::REVERSED),
                ),
                Span::styled(after, Style::default().fg(t.text)),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::raw(left_pad.clone()),
                Span::styled(row.clone(), Style::default().fg(t.text)),
            ]));
        }
    }

    lines.push(Line::from(Span::styled(rule, rule_style)));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Render Pi's flat inline autocomplete dropdown directly below the editor's bottom rule.
fn render_inline_autocomplete(
    frame: &mut Frame<'_>,
    area: Rect,
    menu: &AutocompleteState,
    pad_x: usize,
    t: &UiTheme,
) {
    if area.height == 0 || area.width == 0 || menu.items.is_empty() {
        return;
    }

    let max_rows = usize::from(area.height.saturating_sub(1)).max(1);
    let visible_rows = menu.items.len().min(max_rows);
    let scroll = clamp_scroll(
        menu.selected,
        menu.scroll_offset,
        visible_rows,
        menu.items.len(),
    );
    let slice = &menu.items[scroll..(scroll + visible_rows).min(menu.items.len())];

    let total_w = usize::from(area.width);
    let indent = " ".repeat(pad_x);
    let indent_w = pad_x;
    let has_any_desc = slice.iter().any(|f| f.item.description.is_some());
    let max_left = slice
        .iter()
        .map(|f| {
            let badge_w = f.item.badge.as_ref().map_or(0, |b| b.chars().count() + 1);
            f.item.label.chars().count() + badge_w
        })
        .max()
        .unwrap_or(10);
    let col_width = if has_any_desc {
        (max_left + 4).clamp(24, (total_w / 2).clamp(24, 38))
    } else {
        total_w.saturating_sub(indent_w + 3)
    };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(visible_rows + 1);
    for (offset, filtered) in slice.iter().enumerate() {
        let abs_idx = scroll + offset;
        let is_selected = abs_idx == menu.selected;
        lines.push(build_inline_item_line(
            filtered,
            is_selected,
            &indent,
            indent_w,
            col_width,
            total_w,
            t,
        ));
    }

    if area.height > visible_rows as u16 {
        lines.push(Line::from(Span::styled(
            format!("{indent}  ({}/{})", menu.selected + 1, menu.items.len()),
            Style::default().fg(t.dim),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn build_inline_item_line(
    filtered: &FilteredItem,
    is_selected: bool,
    indent: &str,
    indent_w: usize,
    col_width: usize,
    total_w: usize,
    t: &UiTheme,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![Span::raw(indent.to_owned())];
    let prefix = if is_selected {
        Span::styled("→ ", Style::default().fg(t.accent))
    } else if filtered.item.is_active {
        Span::styled("✓ ", Style::default().fg(t.success))
    } else {
        Span::raw("  ")
    };
    spans.push(prefix);

    let (base_style, match_style) = if is_selected {
        (
            Style::default().fg(t.accent),
            Style::default()
                .fg(t.accent)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )
    } else {
        (
            Style::default().fg(t.text),
            Style::default()
                .fg(t.accent)
                .add_modifier(Modifier::BOLD),
        )
    };

    let max_label_len = if filtered.item.description.is_some() {
        col_width.saturating_sub(2).max(4)
    } else {
        total_w.saturating_sub(indent_w + 3).max(4)
    };
    let (label_spans, label_len) = highlighted_label_spans(
        &filtered.item.label,
        &filtered.label_indices,
        max_label_len,
        base_style,
        match_style,
    );
    spans.extend(label_spans);

    let mut used = indent_w + 2 + label_len;
    if let Some(ref badge) = filtered.item.badge
        && used + 1 + badge.chars().count() < total_w
    {
        spans.push(Span::styled(
            format!(" {badge}"),
            Style::default().fg(t.dim),
        ));
        used += 1 + badge.chars().count();
    }

    if let Some(ref desc) = filtered.item.description {
        let target_col = indent_w + 2 + col_width;
        let pad = target_col.saturating_sub(used).max(2);
        if used + pad < total_w {
            spans.push(Span::raw(" ".repeat(pad)));
            used += pad;
            let rem = total_w.saturating_sub(used);
            if rem > 0 {
                let desc_text = truncate_chars(desc, rem);
                let desc_style = if is_selected {
                    Style::default().fg(t.accent)
                } else {
                    Style::default().fg(t.muted)
                };
                spans.push(Span::styled(desc_text, desc_style));
            }
        }
    }

    Line::from(spans)
}

/// Compute the exact height needed by `render_picker` so the bottom rule sits flush above the footer.
fn picker_panel_height(picker: &PickerState, max_height: u16) -> u16 {
    let desired_items = picker.filtered.len().clamp(1, PICKER_MAX_VISIBLE) as u16;
    let has_subtitle = picker.subtitle.is_some();
    let has_detail = picker
        .selected_item()
        .and_then(|f| f.item.detail.as_ref())
        .is_some();
    // Exact rows rendered by `render_picker`:
    // top_rule(1) + title(1) + [subtitle(1)] + query(1) + blank(1)
    // + items(N) + counter(1) + [blank(1) + detail(1)] + hint(1) + bottom_rule(1)
    let base_chrome = 7 + u16::from(has_subtitle);
    let detail_chrome = if has_detail { 2 } else { 0 };
    let desired = base_chrome + desired_items + detail_chrome;
    desired.min(max_height).max(6)
}

/// Render Pi's inline horizontal-rule selector panel (`/model`, `/thinking`, `/provider`, `/resume`, `/settings`, `/theme`, `/mcp`).
fn render_picker(frame: &mut Frame<'_>, area: Rect, picker: &PickerState, t: &UiTheme) {
    if area.height < 5 || area.width < 8 {
        return;
    }

    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let selected_detail = picker
        .selected_item()
        .and_then(|f| f.item.detail.as_deref());

    let show_subtitle = picker.subtitle.is_some();
    let base_chrome: u16 = 7 + u16::from(show_subtitle);
    let show_detail = selected_detail.is_some() && area.height >= base_chrome + 3;
    let chrome: u16 = base_chrome + if show_detail { 2 } else { 0 };
    let max_item_rows = usize::from(area.height.saturating_sub(chrome)).max(1);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));

    // Top horizontal rule
    lines.push(Line::from(Span::styled(
        rule.clone(),
        Style::default().fg(t.border),
    )));

    // Header line (with scope indicator on the right for `/resume`, matching Pi!)
    if picker.kind == PickerKind::Resume {
        let scope_label = if picker.scope_all {
            "○ Current Folder | ◉ All"
        } else {
            "◉ Current Folder | ○ All"
        };
        let left = format!(" {}", picker.title);
        let pad = total_w
            .saturating_sub(left.chars().count() + scope_label.chars().count() + 1)
            .max(2);
        lines.push(Line::from(vec![
            Span::styled(
                left,
                Style::default().fg(t.text).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(pad)),
            Span::styled(scope_label, Style::default().fg(t.accent)),
        ]));
    } else {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {}", picker.title), total_w),
            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
        )));
    }

    if let Some(ref sub) = picker.subtitle {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {sub}"), total_w),
            Style::default().fg(t.muted),
        )));
    }

    // Search query / inline rename line (`> query`)
    if let Some((_, ref rename_buf)) = picker.renaming {
        lines.push(Line::from(vec![
            Span::styled(" Rename: ", Style::default().fg(t.accent)),
            Span::styled(rename_buf.clone(), Style::default().fg(t.text)),
            Span::styled(
                " ",
                Style::default()
                    .fg(t.text)
                    .add_modifier(Modifier::REVERSED),
            ),
        ]));
    } else {
        let qchars: Vec<char> = picker.query.chars().collect();
        let c = picker.query[..picker.cursor.min(picker.query.len())]
            .chars()
            .count()
            .min(qchars.len());
        let before: String = qchars[..c].iter().collect();
        let cur_ch: String = qchars
            .get(c)
            .map_or_else(|| " ".to_owned(), ToString::to_string);
        let after: String = if c < qchars.len() {
            qchars[c + 1..].iter().collect()
        } else {
            String::new()
        };
        lines.push(Line::from(vec![
            Span::styled("> ", Style::default().fg(t.muted)),
            Span::styled(before, Style::default().fg(t.text)),
            Span::styled(
                cur_ch,
                Style::default()
                    .fg(t.text)
                    .add_modifier(Modifier::REVERSED),
            ),
            Span::styled(after, Style::default().fg(t.text)),
        ]));
    }

    lines.push(Line::from(""));

    // Items
    if picker.filtered.is_empty() {
        let custom_query = picker.query.trim();
        let (empty_msg, empty_style) = if picker.kind == PickerKind::Resume && !picker.scope_all {
            (
                "  No sessions in current folder. Press Tab to view all.".to_owned(),
                Style::default().fg(t.dim),
            )
        } else if picker.kind == PickerKind::Handoff && !custom_query.is_empty() {
            (
                format!("  Press Enter to hand off to: {custom_query}"),
                Style::default().fg(t.accent),
            )
        } else if picker.kind == PickerKind::Provider && !custom_query.is_empty() {
            (
                format!("  Press Enter to switch to: {custom_query}"),
                Style::default().fg(t.accent),
            )
        } else {
            ("  No matches".to_owned(), Style::default().fg(t.dim))
        };
        lines.push(Line::from(Span::styled(empty_msg, empty_style)));
    } else {
        let visible_rows = picker.filtered.len().min(max_item_rows);
        let scroll = clamp_scroll(
            picker.selected,
            picker.scroll_offset,
            visible_rows,
            picker.filtered.len(),
        );
        let slice = &picker.filtered[scroll..(scroll + visible_rows).min(picker.filtered.len())];

        let max_left_col = slice
            .iter()
            .map(|f| {
                let badge_w = f.item.badge.as_ref().map_or(0, |b| b.chars().count() + 1);
                f.item.label.chars().count() + badge_w
            })
            .max()
            .unwrap_or(14)
            .clamp(10, 36);

        for (offset, filtered) in slice.iter().enumerate() {
            let abs_idx = scroll + offset;
            let is_selected = abs_idx == picker.selected;
            let mut spans: Vec<Span<'static>> = Vec::new();

            if picker.kind == PickerKind::Settings || picker.kind == PickerKind::Mcp {
                if is_selected {
                    spans.push(Span::styled("→ ", Style::default().fg(t.accent)));
                } else {
                    spans.push(Span::raw("  "));
                }
            } else {
                if is_selected {
                    spans.push(Span::styled("→ ", Style::default().fg(t.accent)));
                } else {
                    spans.push(Span::raw("  "));
                }
                if filtered.item.is_active {
                    spans.push(Span::styled("✓ ", Style::default().fg(t.success)));
                } else {
                    spans.push(Span::raw("  "));
                }
            }

            let gutter_w = if picker.kind == PickerKind::Settings || picker.kind == PickerKind::Mcp {
                2
            } else {
                4
            };

            let (base_style, match_style) = if is_selected {
                (
                    Style::default().fg(t.accent),
                    Style::default()
                        .fg(t.accent)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                )
            } else {
                (
                    Style::default().fg(t.text),
                    Style::default()
                        .fg(t.accent)
                        .add_modifier(Modifier::BOLD),
                )
            };

            let max_label = total_w.saturating_sub(gutter_w + 2).max(4);
            let (label_spans, label_len) = highlighted_label_spans(
                &filtered.item.label,
                &filtered.label_indices,
                max_label,
                base_style,
                match_style,
            );
            spans.extend(label_spans);
            let mut used = gutter_w + label_len;

            if let Some(ref badge) = filtered.item.badge {
                let badge_len = 1 + badge.chars().count();
                if used + badge_len <= total_w {
                    spans.push(Span::styled(
                        format!(" {badge}"),
                        Style::default().fg(t.dim),
                    ));
                    used += badge_len;
                }
            }
            if filtered.item.is_active
                && picker.kind == PickerKind::Model
                && used + 10 <= total_w
            {
                spans.push(Span::styled(" · active", Style::default().fg(t.dim)));
                used += 9;
            }

            if let Some(ref desc) = filtered.item.description {
                let target_col = gutter_w + max_left_col + 3;
                let pad = target_col.saturating_sub(used).max(2);
                if used + pad < total_w {
                    spans.push(Span::raw(" ".repeat(pad)));
                    used += pad;
                    let rem = total_w.saturating_sub(used);
                    let desc_style = if picker.kind == PickerKind::Settings && is_selected {
                        Style::default().fg(t.accent)
                    } else {
                        Style::default().fg(t.muted)
                    };
                    let desc_shown = truncate_chars(desc, rem);
                    let desc_len = desc_shown.chars().count();
                    spans.push(Span::styled(desc_shown, desc_style));
                    used += desc_len;
                }
                // On `/thinking`, place ` · active` cleanly AFTER description (exact Pi layout!).
                if filtered.item.is_active
                    && picker.kind == PickerKind::Thinking
                    && used + 9 <= total_w
                {
                    spans.push(Span::styled(" · active", Style::default().fg(t.dim)));
                }
            }

            lines.push(Line::from(spans));
        }
    }

    // Counter line `  (1/77)`
    let counter = if picker.filtered.is_empty() {
        format!("  (0/{})", picker.total_count())
    } else if picker.filtered.len() == picker.total_count() {
        format!("  ({}/{})", picker.selected + 1, picker.filtered.len())
    } else {
        format!(
            "  ({}/{} of {})",
            picker.selected + 1,
            picker.filtered.len(),
            picker.total_count()
        )
    };
    lines.push(Line::from(Span::styled(counter, Style::default().fg(t.dim))));

    if show_detail && let Some(detail) = selected_detail {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!("  {detail}"), total_w),
            Style::default().fg(t.muted),
        )));
    }

    lines.push(Line::from(Span::styled(
        truncate_chars(&format!("  {}", picker.hint), total_w),
        Style::default().fg(t.dim),
    )));

    lines.push(Line::from(Span::styled(
        rule,
        Style::default().fg(t.border),
    )));

    frame.render_widget(Paragraph::new(lines), area);
}

fn approval_panel_height(req: &ApprovalRequest, total_h: u16) -> u16 {
    let detail_rows = u16::from(req.detail.is_some()) * 2;
    let opt_rows = req.options.len().max(1) as u16;
    let desired = 6 + detail_rows + opt_rows;
    desired.min(total_h.saturating_sub(6)).max(6)
}

/// Render tool approval prompts in Pi's clean inline horizontal-rule selector style (no loud popup box!).
fn render_inline_approval(
    frame: &mut Frame<'_>,
    area: Rect,
    req: &ApprovalRequest,
    selected: usize,
    t: &UiTheme,
) {
    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let mut lines = vec![
        Line::from(Span::styled(rule.clone(), Style::default().fg(t.warning))),
        Line::from(Span::styled(
            truncate_chars(&format!(" {}", req.title), total_w),
            Style::default()
                .fg(t.warning)
                .add_modifier(Modifier::BOLD),
        )),
    ];

    if let Some(ref detail) = req.detail {
        let single = detail.replace('\n', " ");
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {single}"), total_w),
            Style::default().fg(t.muted),
        )));
    }
    lines.push(Line::from(""));

    for (idx, opt) in req.options.iter().enumerate() {
        let is_sel = idx == selected;
        let prefix = if is_sel { "→ " } else { "  " };
        let style = if is_sel {
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.text)
        };
        lines.push(Line::from(Span::styled(
            format!(" {prefix}{}", opt.label),
            style,
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " ↑/↓ select · Enter confirm · Escape cancel",
        Style::default().fg(t.dim),
    )));
    lines.push(Line::from(Span::styled(rule, Style::default().fg(t.warning))));
    frame.render_widget(Paragraph::new(lines), area);
}

fn dialog_panel_height(dlg: &PendingUiDialog, total_h: u16) -> u16 {
    let msg_rows = u16::from(dlg.request.message.is_some());
    let body_rows = match dlg.request.kind {
        UiDialogKind::Confirm | UiDialogKind::Input | UiDialogKind::Editor => 2,
        UiDialogKind::Select => dlg.request.options.len().clamp(1, 8) as u16,
    };
    let desired = 6 + msg_rows + body_rows;
    desired.min(total_h.saturating_sub(6)).max(6)
}

/// Render Pi extension `ctx.ui.select/confirm/input/editor` dialogs inline between horizontal rules (exact Pi style).
fn render_inline_dialog(frame: &mut Frame<'_>, area: Rect, dlg: &PendingUiDialog, t: &UiTheme) {
    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let mut lines = vec![
        Line::from(Span::styled(rule.clone(), Style::default().fg(t.border_accent))),
        Line::from(Span::styled(
            truncate_chars(&format!(" {}", dlg.request.title), total_w),
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        )),
    ];

    if let Some(ref message) = dlg.request.message {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {message}"), total_w),
            Style::default().fg(t.muted),
        )));
    }
    lines.push(Line::from(""));

    match dlg.request.kind {
        UiDialogKind::Confirm => {
            for (idx, label) in ["Confirm", "Cancel"].iter().enumerate() {
                let is_sel = idx == dlg.selected;
                let prefix = if is_sel { "→ " } else { "  " };
                let style = if is_sel {
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.text)
                };
                lines.push(Line::from(Span::styled(format!(" {prefix}{label}"), style)));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " Enter confirm · y/n · Escape cancel",
                Style::default().fg(t.dim),
            )));
        }
        UiDialogKind::Select => {
            for (idx, opt) in dlg.request.options.iter().take(8).enumerate() {
                let is_sel = idx == dlg.selected;
                let prefix = if is_sel { "→ " } else { "  " };
                let style = if is_sel {
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.text)
                };
                lines.push(Line::from(Span::styled(format!(" {prefix}{opt}"), style)));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " ↑/↓ select · Enter choose · Escape cancel",
                Style::default().fg(t.dim),
            )));
        }
        UiDialogKind::Input | UiDialogKind::Editor => {
            let shown = if dlg.text_input.is_empty() {
                dlg.request
                    .placeholder
                    .as_deref()
                    .unwrap_or("")
                    .to_owned()
            } else {
                dlg.text_input.clone()
            };
            lines.push(Line::from(vec![
                Span::styled(" > ", Style::default().fg(t.accent)),
                Span::styled(
                    shown,
                    Style::default().fg(if dlg.text_input.is_empty() {
                        t.dim
                    } else {
                        t.text
                    }),
                ),
                Span::styled(
                    " ",
                    Style::default()
                        .fg(t.text)
                        .add_modifier(Modifier::REVERSED),
                ),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " Enter submit · Escape cancel",
                Style::default().fg(t.dim),
            )));
        }
    }

    lines.push(Line::from(Span::styled(
        rule,
        Style::default().fg(t.border_accent),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Render Pi's exact 2-line footer (+ optional 3rd line for extension status badges):
/// Line 1: `/path/to/cwd (git-branch)` [+ ` · session-name`]
/// Line 2: `↑26k ↓560 R20k $0.029 2.9%/872k (auto)`   ...   `(provider) model • thinking`
fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let t = &state.theme;
    let total_w = usize::from(area.width);
    let dim_style = Style::default().fg(t.dim);

    // Line 1: `<cwd> (<branch>)`
    let cwd_display = format_cwd_display(&state.cwd);
    let mut header_line = match &state.git_branch {
        Some(b) => format!("{cwd_display} ({b})"),
        None => cwd_display,
    };
    if let Some(ref name) = state.session_name
        && !name.is_empty()
    {
        header_line.push_str(" · ");
        header_line.push_str(name);
    }
    if let Some(ref parent) = state.parent_pane_id
        && !parent.is_empty()
    {
        let short = &parent[parent.len().saturating_sub(6)..];
        header_line.push_str(" · ↳ subagent of ");
        header_line.push_str(short);
    }
    let first_line = Line::from(Span::styled(truncate_chars(&header_line, total_w), dim_style));

    // Line 2: left = token/cost/context stats, right = `(<provider>) <model> • <thinking>`
    let left_stats = format_footer_stats(state);
    let right_model = format_footer_model(state);

    let left_w = left_stats.chars().count();
    let right_w = right_model.chars().count();
    let second_line = if left_w + right_w + 2 <= total_w {
        let gap = total_w - left_w - right_w;
        Line::from(vec![
            Span::styled(left_stats, dim_style),
            Span::raw(" ".repeat(gap)),
            Span::styled(right_model, dim_style),
        ])
    } else if right_w < total_w {
        let max_left = total_w.saturating_sub(right_w + 2);
        Line::from(vec![
            Span::styled(truncate_chars(&left_stats, max_left), dim_style),
            Span::raw("  "),
            Span::styled(right_model, dim_style),
        ])
    } else {
        Line::from(Span::styled(truncate_chars(&right_model, total_w), dim_style))
    };

    let mut lines = vec![first_line, second_line];

    // Optional line 3: extension status badges (parse ANSI SGR into styled Ratatui spans so column widths never drift)
    if !state.status_badges.is_empty() && area.height >= 3 {
        let mut spans = vec![Span::raw(" ")];
        for (i, badge) in state.status_badges.values().enumerate() {
            if i > 0 {
                spans.push(Span::raw("  "));
            }
            spans.extend(parse_ansi_spans(badge, t.success));
        }
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn format_cwd_display(cwd: &Path) -> String {
    let full = cwd.to_string_lossy();
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(rest) = full.strip_prefix(&home)
    {
        return format!("~{rest}");
    }
    full.into_owned()
}

fn format_footer_stats(state: &AppState) -> String {
    let tel = &state.telemetry;
    let mut parts: Vec<String> = Vec::new();
    if tel.has_usage {
        if tel.total_input > 0 {
            parts.push(format!("↑{}", format_token_count(tel.total_input)));
        }
        if tel.total_output > 0 {
            parts.push(format!("↓{}", format_token_count(tel.total_output)));
        }
        if tel.total_cache_read > 0 {
            parts.push(format!("R{}", format_token_count(tel.total_cache_read)));
            let denom = tel.total_input + tel.total_cache_read;
            if denom > 0 {
                let hit_pct = (tel.total_cache_read as f64 / denom as f64) * 100.0;
                parts.push(format!("CH{hit_pct:.1}%"));
            }
        }
        if tel.total_cost_usd > 0.0 {
            parts.push(format!("${:.3}", tel.total_cost_usd));
        }
    }

    let auto_tag = if state.auto_compact { " (auto)" } else { "" };
    if let Some(win) = tel.context_window
        && win > 0
    {
        let pct = (tel.last_context_tokens as f64 / win as f64) * 100.0;
        parts.push(format!("{pct:.1}%/{}{auto_tag}", format_token_count(win)));
    } else if !tel.has_usage {
        parts.push(format!("0.0%{auto_tag}"));
    }

    parts.join(" ")
}

fn format_footer_model(state: &AppState) -> String {
    let (display_provider, display_model): (String, &str) = match state.model.as_deref() {
        Some(m) if state.provider == "auto" => match m.split_once(':') {
            Some((child_prov, child_model)) => match child_model.split_once('/') {
                Some((sub_prov, model_id)) => {
                    if child_prov == "pi" || sub_prov == child_prov {
                        (format!("auto:{child_prov}"), model_id)
                    } else {
                        (format!("auto:{child_prov}"), child_model)
                    }
                }
                None => (format!("auto:{child_prov}"), child_model),
            },
            None => (state.provider.clone(), m),
        },
        Some(m) => match m.split_once('/') {
            Some((sub_prov, model_id)) => {
                // When running on the native `pi` driver, show Pi's own model provider e.g. `(ai-router) gpt-6.1-sol`.
                // For other harnesses, drop redundant `<provider>/` prefixes (e.g. `opencode/foo` -> `(opencode) foo`),
                // but keep distinct sub-providers visible (e.g. `(opencode) opencode-go/foo`) so billing tiers stay clear.
                if state.provider == "pi" {
                    (sub_prov.to_owned(), model_id)
                } else if sub_prov == state.provider {
                    (state.provider.clone(), model_id)
                } else {
                    (state.provider.clone(), m)
                }
            }
            None => (state.provider.clone(), m),
        },
        None => (state.provider.clone(), "default"),
    };

    if state.thinking_level == hux_core::ThinkingLevel::Off {
        format!("({display_provider}) {display_model}")
    } else {
        format!(
            "({display_provider}) {display_model} • {}",
            state.thinking_level.as_str()
        )
    }
}

/// Pad a full-width background line to `width` columns so tinted blocks span edge-to-edge like Pi.
fn padded_bg_line(text: &str, width: usize, style: Style) -> Line<'static> {
    let char_w = text.chars().count();
    let padded = if char_w < width {
        format!("{text}{}", " ".repeat(width - char_w))
    } else {
        truncate_chars(text, width)
    };
    Line::from(Span::styled(padded, style))
}

fn padded_bg_spans(mut spans: Vec<Span<'static>>, width: usize, bg: Color) -> Line<'static> {
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    if used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(bg),
        ));
    }
    Line::from(spans)
}

/// Replace any cell whose symbol contains a control character with a space.
fn scrub_control_cells(buf: &mut Buffer) {
    for cell in &mut buf.content {
        if cell.symbol().chars().any(char::is_control) {
            cell.set_symbol(" ");
        }
    }
}

/// Turn one line of raw process output into what a terminal would display:
/// `\r` returns to column 0 and overwrites (`Rebasing (1/1)\rSuccessfully…`
/// shows only the final text), `\b` steps back, tabs expand to 8-column stops,
/// ANSI escape sequences are dropped, and other control characters are removed.
pub(crate) fn terminal_visible_line(line: &str) -> String {
    if !line.chars().any(char::is_control) {
        return line.to_owned();
    }
    let mut cells: Vec<char> = Vec::with_capacity(line.len());
    let mut col = 0usize;
    let mut chars = line.chars().peekable();
    let put = |cells: &mut Vec<char>, col: &mut usize, ch: char| {
        if *col < cells.len() {
            cells[*col] = ch;
        } else {
            cells.resize(*col, ' ');
            cells.push(ch);
        }
        *col += 1;
    };
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => col = 0,
            '\u{8}' => col = col.saturating_sub(1),
            '\t' => {
                let next = (col / 8 + 1) * 8;
                while col < next {
                    put(&mut cells, &mut col, ' ');
                }
            }
            '\u{1b}' => match chars.next() {
                // CSI: parameters/intermediates until a final byte 0x40..=0x7E.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC / DCS / APC / PM / SOS: until BEL or ST (ESC \).
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Two-byte escapes (ESC 7, ESC =, …): drop both.
                _ => {}
            },
            c if c.is_control() => {}
            c => put(&mut cells, &mut col, c),
        }
    }
    cells.into_iter().collect()
}

fn wrap_plain(text: &str, max_width: usize) -> Vec<String> {
    let w = max_width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= w {
        return vec![text.to_owned()];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let end = (start + w).min(chars.len());
        if end < chars.len() {
            // Try word boundary within last third
            let mut break_at = end;
            for idx in (start + (w / 2)..end).rev() {
                if chars[idx].is_whitespace() {
                    break_at = idx;
                    break;
                }
            }
            out.push(chars[start..break_at].iter().collect());
            start = if break_at < end {
                break_at + 1
            } else {
                break_at
            };
        } else {
            out.push(chars[start..end].iter().collect());
            break;
        }
    }
    out
}

fn wrap_styled_lines(input: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    let w = width.max(1);
    let mut out = Vec::with_capacity(input.len());
    for line in input {
        if line.width() <= w {
            out.push(line);
            continue;
        }
        // Simple character-safe wrap preserving span styles
        let mut cur_spans: Vec<Span<'static>> = Vec::new();
        let mut cur_len = 0usize;
        for span in line.spans {
            let style = span.style;
            let mut chunk = String::new();
            for ch in span.content.chars() {
                if cur_len >= w {
                    if !chunk.is_empty() {
                        cur_spans.push(Span::styled(std::mem::take(&mut chunk), style));
                    }
                    out.push(Line::from(std::mem::take(&mut cur_spans)));
                    cur_spans.push(Span::raw(" "));
                    cur_len = 1;
                }
                chunk.push(ch);
                cur_len += 1;
            }
            if !chunk.is_empty() {
                cur_spans.push(Span::styled(chunk, style));
            }
        }
        if !cur_spans.is_empty() {
            out.push(Line::from(cur_spans));
        }
    }
    out
}

fn clamp_scroll(selected: usize, current_offset: usize, visible: usize, total: usize) -> usize {
    let vis = visible.max(1);
    let mut offset = current_offset;
    if selected < offset {
        offset = selected;
    } else if selected >= offset + vis {
        offset = selected + 1 - vis;
    }
    offset.min(total.saturating_sub(vis))
}

fn highlighted_label_spans(
    text: &str,
    indices: &[usize],
    max_chars: usize,
    base_style: Style,
    match_style: Style,
) -> (Vec<Span<'static>>, usize) {
    let chars: Vec<char> = text.chars().collect();
    let truncated = chars.len() > max_chars;
    let take_len = if truncated {
        max_chars.saturating_sub(1)
    } else {
        chars.len()
    };

    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut buf_matched = false;
    let mut match_ptr = 0;

    for (ci, &ch) in chars.iter().take(take_len).enumerate() {
        while match_ptr < indices.len() && indices[match_ptr] < ci {
            match_ptr += 1;
        }
        let is_matched = match_ptr < indices.len() && indices[match_ptr] == ci;
        if !buf.is_empty() && is_matched != buf_matched {
            let style = if buf_matched { match_style } else { base_style };
            spans.push(Span::styled(std::mem::take(&mut buf), style));
        }
        buf_matched = is_matched;
        buf.push(ch);
    }

    if !buf.is_empty() {
        let style = if buf_matched { match_style } else { base_style };
        spans.push(Span::styled(buf, style));
    }
    if truncated && max_chars > 0 {
        spans.push(Span::styled("…", base_style));
        return (spans, take_len + 1);
    }
    (spans, take_len)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Parse an ANSI SGR-styled string (such as Pi extension `setStatus` or `setWidget` output)
/// into proper Ratatui `Span`s so extension colors render faithfully without corrupting terminal widths.
fn parse_ansi_spans(input: &str, default_fg: Color) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut style = Style::default().fg(default_fg);
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            // Find CSI terminator (0x40..=0x7E)
            let mut j = i + 2;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), style));
                }
                if bytes[j] == b'm' {
                    let params = &input[i + 2..j];
                    apply_sgr_params(params, &mut style, default_fg);
                }
                i = j + 1;
                continue;
            }
        }
        if let Some(ch) = input[i..].chars().next() {
            if !ch.is_control() {
                buf.push(ch);
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    if !buf.is_empty() {
        spans.push(Span::styled(buf, style));
    }
    spans
}

fn apply_sgr_params(params: &str, style: &mut Style, default_fg: Color) {
    let codes: Vec<u16> = if params.is_empty() {
        vec![0]
    } else {
        params
            .split(';')
            .map(|p| p.parse::<u16>().unwrap_or(0))
            .collect()
    };
    let mut idx = 0;
    while idx < codes.len() {
        match codes[idx] {
            0 => *style = Style::default().fg(default_fg),
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            30 => *style = style.fg(Color::Black),
            31 => *style = style.fg(Color::Red),
            32 => *style = style.fg(Color::Green),
            33 => *style = style.fg(Color::Yellow),
            34 => *style = style.fg(Color::Blue),
            35 => *style = style.fg(Color::Magenta),
            36 => *style = style.fg(Color::Cyan),
            37 => *style = style.fg(Color::Gray),
            39 => *style = style.fg(default_fg),
            90 => *style = style.fg(Color::DarkGray),
            91 => *style = style.fg(Color::LightRed),
            92 => *style = style.fg(Color::LightGreen),
            93 => *style = style.fg(Color::LightYellow),
            94 => *style = style.fg(Color::LightBlue),
            95 => *style = style.fg(Color::LightMagenta),
            96 => *style = style.fg(Color::LightCyan),
            97 => *style = style.fg(Color::White),
            38 if idx + 2 < codes.len() && codes[idx + 1] == 5 => {
                *style = style.fg(Color::Indexed(codes[idx + 2] as u8));
                idx += 2;
            }
            38 if idx + 4 < codes.len() && codes[idx + 1] == 2 => {
                *style = style.fg(Color::Rgb(
                    codes[idx + 2] as u8,
                    codes[idx + 3] as u8,
                    codes[idx + 4] as u8,
                ));
                idx += 4;
            }
            48 if idx + 2 < codes.len() && codes[idx + 1] == 5 => {
                *style = style.bg(Color::Indexed(codes[idx + 2] as u8));
                idx += 2;
            }
            48 if idx + 4 < codes.len() && codes[idx + 1] == 2 => {
                *style = style.bg(Color::Rgb(
                    codes[idx + 2] as u8,
                    codes[idx + 3] as u8,
                    codes[idx + 4] as u8,
                ));
                idx += 4;
            }
            49 => *style = style.bg(Color::Reset),
            _ => {}
        }
        idx += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use hux_core::{ApprovalMode, ModelInfo, ThinkingLevel};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::menu::{PickerKind, PickerState, model_items};

    fn transcript_fixture() -> AppState {
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".into(),
            None,
            ApprovalMode::default(),
            "s".into(),
        );
        for turn in 0..40 {
            state.items.push(TranscriptItem::User {
                text: format!("question {turn}"),
            });
            state.append_thinking_delta(&format!("thinking about {turn}"));
            state.append_text_delta(&format!("## Answer {turn}\n\nSome **bold** text and `code`."));
            state.upsert_tool(
                &format!("t{turn}"),
                "bash",
                None,
                ToolCallStatus::InProgress,
                Some(serde_json::json!({ "command": format!("echo {turn}") })),
                None,
                Vec::new(),
            );
        }
        state
    }

    /// A state with the same items and settings but no cached layouts.
    fn uncached_copy(state: &AppState) -> AppState {
        let mut fresh = transcript_fixture();
        fresh.items = crate::app::Transcript::from(state.items.to_vec());
        fresh.hide_thinking = state.hide_thinking;
        fresh.expand_tools = state.expand_tools;
        fresh.scroll_from_bottom = state.scroll_from_bottom;
        fresh
    }

    fn draw(state: &mut AppState, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw_ui(frame, state)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn cached_transcript_matches_a_fresh_layout_after_every_change() {
        let mut state = transcript_fixture();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut check = |state: &mut AppState, width: u16, step: &str| {
            terminal.backend_mut().resize(width, 30);
            terminal.draw(|frame| draw_ui(frame, state)).unwrap();
            let expected = draw(&mut uncached_copy(state), width, 30);
            assert_eq!(terminal.backend().buffer(), &expected, "after {step}");
        };

        check(&mut state, 100, "first draw");
        check(&mut state, 100, "an unchanged redraw");
        // Mutate an item well above the newest one.
        state.scroll_from_bottom = 25;
        check(&mut state, 100, "scrolling up");
        state.upsert_tool(
            "t39",
            "bash",
            None,
            ToolCallStatus::Completed,
            None,
            Some("line one\nline two\nline three".into()),
            Vec::new(),
        );
        check(&mut state, 100, "completing a tool");
        state.scroll_from_bottom = 0;
        state.append_text_delta("streamed **tail**");
        check(&mut state, 100, "a streamed delta");
        state.expand_tools = true;
        check(&mut state, 100, "expanding tools");
        state.hide_thinking = true;
        check(&mut state, 100, "hiding thinking");
        check(&mut state, 64, "a narrower terminal");
        state.items.clear();
        check(&mut state, 64, "clearing");
        state.items.extend(transcript_fixture().items.to_vec());
        check(&mut state, 64, "restoring a transcript");
    }

    fn test_state(provider: &str, model: Option<&str>, thinking: ThinkingLevel) -> AppState {
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            provider.to_owned(),
            model.map(str::to_owned),
            ApprovalMode::Ask,
            "test-session".to_owned(),
        );
        state.thinking_level = thinking;
        state
    }

    #[test]
    fn footer_model_preserves_distinct_sub_providers() {
        assert_eq!(
            format_footer_model(&test_state(
                "pi",
                Some("ai-router/gpt-6.1-sol"),
                ThinkingLevel::High
            )),
            "(ai-router) gpt-6.1-sol • high"
        );
        assert_eq!(
            format_footer_model(&test_state(
                "opencode",
                Some("opencode/deepseek-v4.1-flash"),
                ThinkingLevel::Medium
            )),
            "(opencode) deepseek-v4.1-flash • medium"
        );
        assert_eq!(
            format_footer_model(&test_state(
                "opencode",
                Some("opencode-go/deepseek-v4.1-flash"),
                ThinkingLevel::Medium
            )),
            "(opencode) opencode-go/deepseek-v4.1-flash • medium"
        );
        assert_eq!(
            format_footer_model(&test_state(
                "auto",
                Some("pi:ai-router/claude-opus-5-5"),
                ThinkingLevel::Off
            )),
            "(auto:pi) claude-opus-5-5"
        );
        assert_eq!(
            format_footer_model(&test_state(
                "auto",
                Some("opencode:opencode-go/deepseek-v4.1-flash"),
                ThinkingLevel::Off
            )),
            "(auto:opencode) opencode-go/deepseek-v4.1-flash"
        );
    }

    #[test]
    fn model_picker_renders_descriptions_on_rows() {
        let models = vec![
            ModelInfo {
                id: "opencode/deepseek-v4.1-flash".to_owned(),
                name: "Personal / OpenCode / DeepSeek V4.1 Flash 1017".to_owned(),
                provider: None,
                context_window: None,
                supports_reasoning: None,
            },
            ModelInfo {
                id: "opencode-go/deepseek-v4.1-flash".to_owned(),
                name: "OpenCode Go / DeepSeek V4.1 Flash 1017".to_owned(),
                provider: None,
                context_window: None,
                supports_reasoning: None,
            },
        ];
        let items = model_items(&models, Some("opencode-go/deepseek-v4.1-flash"));
        let picker = PickerState::new(PickerKind::Model, "Models (opencode)", None, items);
        let backend = TestBackend::new(110, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        let theme = UiTheme::default();
        terminal
            .draw(|frame| render_picker(frame, frame.area(), &picker, &theme))
            .unwrap();

        let buf = terminal.backend().buffer();
        let rendered: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("OpenCode Go / DeepSeek V4.1 Flash 1017"),
            "expected OpenCode Go description in picker rows:\n{rendered}"
        );
        assert!(
            rendered.contains("Personal / OpenCode / DeepSeek V4.1 Flash 1017"),
            "expected Personal / OpenCode description in picker rows:\n{rendered}"
        );
    }

    /// More image files than the decoded-image cache holds must not be read
    /// and decoded again on every recheck while none of them changed.
    #[test]
    fn image_rechecks_only_relayout_changed_files() {
        let dir = std::env::temp_dir().join(format!(
            "hux-recheck-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let count = 40;
        let paths: Vec<PathBuf> = (0..count)
            .map(|i| {
                let path = dir.join(format!("shot{i}.png"));
                image::RgbImage::new(4, 4).save(&path).unwrap();
                path
            })
            .collect();
        let items = crate::app::Transcript::from(
            paths
                .iter()
                .map(|p| TranscriptItem::User {
                    text: p.display().to_string(),
                })
                .collect::<Vec<_>>(),
        );
        let theme = UiTheme::default();
        let ctx = ItemLayoutContext {
            width: 80,
            t: &theme,
            cwd: &dir,
            hide_thinking: false,
            expand_tools: false,
            inline_images_active: true,
            cell_metrics: CellMetrics::default(),
            max_image_cols: 20,
        };
        let mut layout = TranscriptLayoutCache::default();
        let t0 = Instant::now();
        layout.refresh(&items, &ctx, &mut ImageCache::default(), t0);
        let keys: Vec<String> = layout
            .entries
            .iter()
            .map(|e| e.as_ref().unwrap().images[0].cache_key.clone())
            .collect();
        assert_eq!(keys.len(), count);

        // A recheck of unchanged files keeps every layout without loading.
        let mut fresh_cache = ImageCache::default();
        let t1 = t0 + IMAGE_FILE_RECHECK * 2;
        layout.refresh(&items, &ctx, &mut fresh_cache, t1);
        assert!(keys.iter().all(|k| fresh_cache.get(k).is_none()));

        // A changed file is laid out (and loaded) again.
        image::RgbImage::new(8, 8).save(&paths[3]).unwrap();
        let t2 = t1 + IMAGE_FILE_RECHECK * 2;
        layout.refresh(&items, &ctx, &mut fresh_cache, t2);
        let new_key = &layout.entries[3].as_ref().unwrap().images[0].cache_key;
        assert_ne!(new_key, &keys[3]);
        assert!(fresh_cache.get(new_key).is_some());
        assert!(keys.iter().all(|k| fresh_cache.get(k).is_none()));

        std::fs::remove_dir_all(&dir).ok();
    }
}
