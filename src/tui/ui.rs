use crate::clock::{Moment, Zone};
use crate::config::KeyBindings;
use crate::history::Conversation;
use crate::search::lexical::stops::StopQuery;
use crate::search::list_line::OriginStopCounts;
#[cfg(test)]
use crate::search::preview::find_normalized_match_ranges;
use crate::search::preview::{
    HighlightQuery, build_context_segments_from_ranges, build_literal_context_segments,
    build_literal_context_segments_from_hits, build_match_segments, build_match_segments_for_query,
    literal_context_texts, merge_match_ranges, sanitize_preview, simple_truncate,
    truncate_around_ranges,
};
use crate::search::query::{EXACT_HINT, QueryKind};
use crate::search::{LexicalEvidence, ListLine, SearchOrigin};
use crate::tui::actions_menu::{self, SessionAction};
use crate::tui::app::{
    ActionAvailability, App, AppMode, BarStatus, DialogMode, HELP_KEY, HeaderRow,
    LOADING_SESSION_LABEL, ListSearchMode, RowCounts, RowLine, SemanticResultMetadata, UserAction,
    ViewSearchMode, ViewState, list_lines_per_item,
};
use crate::tui::theme::{self, Theme};
use crate::tui::viewer::{
    self, CallRange, LineStyle, RenderedLine, day_at_line, format_coarse_duration, session_dates,
    short_date,
};
use chrono::{DateTime, Local, NaiveDate};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Position;
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph};
use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Get the current theme
fn th() -> &'static Theme {
    theme::detect_theme()
}

/// Convert theme RGB tuple to ratatui Color
fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

/// The search bar's cue to the key that lists the filters in force. One string
/// so the width it is budgeted and the spans it renders as cannot disagree.
const FILTER_CUE: &str = " · ^L filters";

/// Format model name for display (e.g., "claude-opus-4-5-20251101" → "opus-4.5")
fn format_model_name(model: &str) -> String {
    // Handle claude-opus-4-5-YYYYMMDD format
    if let Some(rest) = model.strip_prefix("claude-opus-4-5-")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return "opus-4.5".to_string();
    }

    // Handle claude-sonnet-4-YYYYMMDD format
    if let Some(rest) = model.strip_prefix("claude-sonnet-4-")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return "sonnet-4".to_string();
    }

    // Handle claude-3-5-sonnet-YYYYMMDD format
    if let Some(rest) = model.strip_prefix("claude-3-5-sonnet-")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return "sonnet-3.5".to_string();
    }

    // Handle claude-3-5-haiku-YYYYMMDD format
    if let Some(rest) = model.strip_prefix("claude-3-5-haiku-")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return "haiku-3.5".to_string();
    }

    // Handle claude-3-opus-YYYYMMDD format
    if let Some(rest) = model.strip_prefix("claude-3-opus-")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return "opus-3".to_string();
    }

    // Handle claude-3-sonnet-YYYYMMDD format
    if let Some(rest) = model.strip_prefix("claude-3-sonnet-")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return "sonnet-3".to_string();
    }

    // Handle claude-3-haiku-YYYYMMDD format
    if let Some(rest) = model.strip_prefix("claude-3-haiku-")
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return "haiku-3".to_string();
    }

    // Unknown format - truncate if too long
    if model.len() > 20 {
        format!("{}…", &model[..19])
    } else {
        model.to_string()
    }
}

/// Format token count with K/M suffix (short form, e.g., "926k")
pub(crate) fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// Format token count with K/M suffix and "tokens" label (long form, e.g., "926k tokens")
fn format_tokens_long(tokens: u64) -> String {
    format!("{} tokens", format_tokens(tokens))
}

/// Render the TUI
pub fn render(frame: &mut Frame, app: &App) {
    match app.app_mode() {
        AppMode::List => render_list_mode(frame, app),
        AppMode::View(state) => render_view_mode(frame, app, state),
    }
}

/// Render the list mode (conversation browser)
fn render_list_mode(frame: &mut Frame, app: &App) {
    let area = frame.area();

    // Outer border wrapping the entire app
    let outer_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(th().border)));
    let inner_area = outer_block.inner(area);
    frame.render_widget(outer_block, area);

    // Graceful degradation for tiny terminals - skip bottom bar if too small
    if inner_area.height < 4 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(2), Constraint::Min(1)])
            .split(inner_area);
        render_search_bar(frame, app, chunks[0]);
        render_list(frame, app, chunks[1]);
        if app.is_opening() {
            dim_area(frame, chunks[1]);
        }
        return;
    }

    // Always reserve space for bottom bar (status, dialog, or hotkeys)
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner_area);

    render_search_bar(frame, app, chunks[0]);
    render_list(frame, app, chunks[1]);
    if app.is_opening() {
        dim_area(frame, chunks[1]);
    }

    if let DialogMode::ConfirmDelete { session } = app.dialog_mode() {
        render_confirm_dialog(frame, app, session, chunks[2]);
    } else {
        render_list_status_bar(frame, app, chunks[2]);
    }

    match app.dialog_mode() {
        DialogMode::Help { scroll } => render_help_overlay(
            frame,
            false,
            false,
            app.semantic_toggle_available(),
            app.has_active_filters(),
            app.keys(),
            *scroll,
        ),
        DialogMode::SemanticDebug => render_semantic_debug_popup(frame, app),
        DialogMode::ActiveFilters => render_active_filters_popup(frame, app),
        DialogMode::Rename { input, cursor, .. } => render_rename_dialog(frame, input, *cursor),
        DialogMode::ActionsMenu { selected, .. } => render_actions_menu(frame, app, *selected),
        _ => {}
    }
}

/// Grey the text in `area`, the list while a session opens or a deleting
/// row. Backgrounds stay, so the selected row still shows which session is
/// opening.
fn dim_area(frame: &mut Frame, area: Rect) {
    frame
        .buffer_mut()
        .set_style(area, Style::default().fg(rgb(th().dim_label)));
}

fn render_status_message(frame: &mut Frame, msg: &str, color: Color, area: Rect) {
    let status_line = Line::from(vec![
        Span::raw("  "),
        Span::styled(msg, Style::default().fg(color)),
    ]);
    let status = Paragraph::new(status_line).style(Style::default().bg(rgb(th().status_bar_bg)));
    frame.render_widget(status, area);
}

fn render_activity_status(frame: &mut Frame, msg: &str, area: Rect) {
    let status_line = Line::from(vec![
        Span::raw("  "),
        Span::styled(msg, Style::default().fg(rgb(th().accent)).bold()),
    ]);
    let status = Paragraph::new(status_line).style(Style::default().bg(rgb(th().status_bar_bg)));
    frame.render_widget(status, area);
}

const ACTIONS_HELP: &str = "Resume, fork, delete or rename";
/// The status bar's name for `Ctrl+X`; the actions menu key has no setting.
const ACTIONS_KEY: &str = "^X";
/// The status bar's name for `Ctrl+R`; the refresh key has no setting.
const REFRESH_KEY: &str = "^R";

/// The key and label styles of a lit or a dimmed hint.
fn hint_styles(is_lit: bool) -> (Style, Style) {
    if is_lit {
        (
            Style::default().fg(rgb(th().accent)),
            Style::default().fg(rgb(th().text_muted)),
        )
    } else {
        (
            Style::default().fg(rgb(th().dim_key)),
            Style::default().fg(rgb(th().dim_label)),
        )
    }
}

fn ctrl(character: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL)
}

/// The spans of the hint for `key`: `key_text`, the bar's name for the key,
/// then `label`, lit as [`App::is_hint_lit`] answers for `key` and `action`.
fn hint_spans(
    app: &App,
    key: impl Into<KeyEvent>,
    action: Option<UserAction>,
    key_text: &'static str,
    label: impl Into<Cow<'static, str>>,
) -> [Span<'static>; 2] {
    let (key_style, label_style) = hint_styles(app.is_hint_lit(key.into(), action));
    [
        Span::styled(key_text, key_style),
        Span::styled(label, label_style),
    ]
}

/// The style of a toggle hint's value: bold accent while the toggle is on
/// and the hint is lit, otherwise the hint's `label_style`.
fn toggle_value_style(is_on: bool, is_lit: bool, label_style: Style) -> Style {
    if is_on && is_lit {
        Style::default().fg(rgb(th().accent)).bold()
    } else {
        label_style
    }
}

fn render_list_status_bar(frame: &mut Frame, app: &App, area: Rect) {
    match app.bar_status() {
        Some(BarStatus::Activity(status)) => {
            render_activity_status(frame, &status, area);
            return;
        }
        Some(BarStatus::Message(message)) => {
            render_status_message(frame, &message, Color::Yellow, area);
            return;
        }
        None => {}
    }

    let mut spans = vec![Span::raw("  ")];
    spans.extend(hint_spans(
        app,
        KeyCode::Enter,
        Some(UserAction::Open),
        "Enter",
        " open  ",
    ));
    spans.extend(hint_spans(
        app,
        ctrl('x'),
        Some(UserAction::ActionsMenu),
        ACTIONS_KEY,
        " actions  ",
    ));

    // Scope toggle (only when project context exists)
    if app.has_project_context() {
        let is_lit = app.is_hint_lit(KeyCode::Tab.into(), None);
        let (key_style, label_style) = hint_styles(is_lit);
        let scope_label = if app.workspace_filter() { "Prj" } else { "All" };
        spans.extend([
            Span::styled("Tab", key_style),
            Span::styled("\u{b7}", label_style),
            Span::styled(
                scope_label,
                toggle_value_style(app.workspace_filter(), is_lit, label_style),
            ),
            Span::raw("  "),
        ]);
    }

    if app.semantic_toggle_available() {
        let is_lit = app.is_hint_lit(ctrl('t'), None);
        let (key_style, label_style) = hint_styles(is_lit);
        let is_semantic = app.list_search_mode() == ListSearchMode::Semantic;
        spans.extend([
            Span::styled("Ctrl+T", key_style),
            Span::styled(" semantic·", label_style),
            Span::styled(
                app.list_search_mode().label(),
                toggle_value_style(is_semantic, is_lit, label_style),
            ),
            Span::raw("  "),
        ]);
    }

    let esc_label = if app.query().is_empty() {
        " quit  "
    } else {
        " clear  "
    };
    let rest = [
        hint_spans(app, HELP_KEY, None, "?", "help  "),
        hint_spans(app, KeyCode::Esc, None, "Esc", esc_label),
        hint_spans(
            app,
            ctrl('r'),
            Some(UserAction::RefreshList),
            REFRESH_KEY,
            " refresh",
        ),
    ];
    let toggle = hint_spans(
        app,
        KeyCode::BackTab,
        None,
        "Shift+Tab",
        format!(" {}  ", QueryKind::of(app.query()).other().label()),
    );
    let width_of = |spans: &[Span]| spans.iter().map(Span::width).sum::<usize>();
    if app.list_search_mode() == ListSearchMode::Lexical
        && width_of(&spans) + width_of(&toggle) + width_of(rest.as_flattened())
            <= area.width as usize
    {
        spans.extend(toggle);
    }
    spans.extend(rest.into_iter().flatten());

    let status_line = Line::from(spans);
    let status = Paragraph::new(status_line).style(Style::default().bg(rgb(th().status_bar_bg)));
    frame.render_widget(status, area);
}

fn semantic_rationale_label(metadata: &SemanticResultMetadata) -> &'static str {
    match metadata.explanation.rationale_kind {
        crate::semantic::types::SemanticRationaleKind::SemanticOnly => "semantic",
        crate::semantic::types::SemanticRationaleKind::LexicalBoosted => "lex boost",
        crate::semantic::types::SemanticRationaleKind::WeakMatch => "weak",
    }
}

fn semantic_row_metadata(metadata: &SemanticResultMetadata) -> String {
    format!("{:.2}", metadata.score_breakdown.hybrid)
}

fn render_active_filters_popup(frame: &mut Frame, app: &App) {
    let filters: Vec<_> = app.active_filters().collect();
    if filters.is_empty() {
        return;
    }
    // Laid out as the shortcuts overlay lays out keys and actions, so two
    // filters read as a column of terms rather than one run-on line.
    let label_width = filters
        .iter()
        .map(|filter| filter.label.chars().count())
        .max()
        .unwrap_or(0);
    let value_width = filters
        .iter()
        .map(|filter| filter.value.chars().count())
        .max()
        .unwrap_or(0);
    let popup = centered_modal_area(
        frame.area(),
        (label_width + value_width + 11) as u16,
        filters.len() as u16 + 4,
    );

    frame.render_widget(Clear, popup);
    let background = Block::default().style(Style::default().bg(rgb(th().overlay_bg)));
    frame.render_widget(background, popup);
    let block = Block::default()
        .title(" Active search filters ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(th().accent)));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.is_empty() {
        return;
    }

    let mut lines = vec![Line::from("")];
    lines.extend(filters.iter().map(|filter| {
        let padding = label_width - filter.label.chars().count();
        Line::from(vec![
            Span::raw("  "),
            Span::styled(
                format!("{}{}", filter.label, " ".repeat(padding)),
                Style::default().fg(rgb(th().accent)),
            ),
            Span::styled(" │ ", Style::default().fg(rgb(th().border))),
            Span::styled(
                filter.value.clone(),
                Style::default().fg(rgb(th().text_primary)),
            ),
        ])
    }));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_semantic_debug_popup(frame: &mut Frame, app: &App) {
    let Some(metadata) = app.semantic_result_metadata_for_selection() else {
        return;
    };
    let area = frame.area();
    let popup = centered_modal_area(area, 68, 10);
    frame.render_widget(Clear, popup);
    let background = Block::default().style(Style::default().bg(rgb(th().overlay_bg)));
    frame.render_widget(background, popup);
    let block = Block::default()
        .title(" Semantic result ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(th().accent)));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.is_empty() {
        return;
    }

    let score = &metadata.score_breakdown;
    let explanation = &metadata.explanation;
    let lines = vec![
        Line::from(vec![
            Span::styled(" hybrid ", Style::default().fg(rgb(th().text_muted))),
            Span::styled(
                format!("{:.2}", score.hybrid),
                Style::default().fg(rgb(th().accent)).bold(),
            ),
            Span::styled("  semantic ", Style::default().fg(rgb(th().text_muted))),
            Span::styled(
                format!("{:.2}", score.semantic),
                Style::default().fg(rgb(th().text_primary)),
            ),
            Span::styled("  lexical ", Style::default().fg(rgb(th().text_muted))),
            Span::styled(
                format!("{:.2}", score.word_match_bonus()),
                Style::default().fg(rgb(th().text_primary)),
            ),
        ]),
        Line::from(vec![
            Span::styled(" rationale ", Style::default().fg(rgb(th().text_muted))),
            Span::styled(
                semantic_rationale_label(metadata),
                Style::default().fg(rgb(th().text_primary)),
            ),
            Span::styled("  quality ", Style::default().fg(rgb(th().text_muted))),
            Span::styled(
                explanation.quality_label,
                Style::default().fg(rgb(th().text_primary)),
            ),
        ]),
        Line::from(vec![
            Span::styled(" chunk ", Style::default().fg(rgb(th().text_muted))),
            Span::styled(
                format!(
                    "{} #{}",
                    explanation.chunk.session, explanation.chunk.chunk_index
                ),
                Style::default().fg(rgb(th().text_primary)),
            ),
        ]),
        Line::from(vec![
            Span::styled(" terms ", Style::default().fg(rgb(th().text_muted))),
            Span::styled(
                if explanation.matched_terms.is_empty() {
                    "(none)".to_string()
                } else {
                    explanation.matched_terms.join(", ")
                },
                Style::default().fg(rgb(th().text_primary)),
            ),
        ]),
        Line::from(vec![
            Span::styled(" preview ", Style::default().fg(rgb(th().text_muted))),
            Span::styled(
                simple_truncate(
                    &sanitize_preview(&explanation.evidence_preview),
                    inner.width.saturating_sub(10) as usize,
                ),
                Style::default().fg(rgb(th().preview)),
            ),
        ]),
        Line::from(""),
        Line::styled(" Esc close", Style::default().fg(rgb(th().text_muted))),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The header's dates in `zone`: the session's range, `Sep 26 – Oct 03`, or
/// the last message's day and time within one day, each with the year when
/// it differs from `today`'s. Taken from the open view's messages once
/// parsed, otherwise from the row's last timestamp and duration.
fn header_dates(conv: &HeaderRow, state: &ViewState, today: NaiveDate, zone: Zone) -> String {
    let span = state
        .parsed_conversation
        .activity_span()
        .map(|(first, last)| (first.with_timezone(&zone), last.with_timezone(&zone)))
        .unwrap_or_else(|| {
            let minutes = conv.duration_minutes.unwrap_or(0);
            let first = conv.timestamp - chrono::Duration::minutes(minutes as i64);
            (
                first.with_timezone(&zone),
                conv.timestamp.with_timezone(&zone),
            )
        });
    session_dates(&span.0, &span.1, today)
}

/// Check if the header (with summary) fits on a single line given terminal width
fn header_fits_single_line(conv: &HeaderRow, dates: &str, terminal_width: u16) -> bool {
    let summary = match &conv.summary {
        Some(s) => s,
        None => return true, // No summary means it's already single line
    };

    let project = conv.project_name.as_deref().unwrap_or("Unknown");

    // Calculate custom title length if present
    let custom_title_len = conv
        .custom_title
        .as_ref()
        .map(|t| t.chars().count() + 3) // + " · "
        .unwrap_or(0);

    // Calculate model length if present
    let model_len = conv
        .model
        .as_ref()
        .map(|m| format_model_name(m).len() + 3) // + " · "
        .unwrap_or(0);

    let msg_count_len = if conv.message_count == 1 {
        "1 message".len()
    } else {
        format!("{} messages", conv.message_count).len()
    };

    // Calculate tokens length if present (use long form for single-line check)
    let tokens_len = if conv.total_tokens > 0 {
        format_tokens_long(conv.total_tokens).len() + 3 // + " · "
    } else {
        0
    };

    let timestamp_len = dates.width();

    // Duration length (if present): " · Xm" or " · Xh Ym" etc.
    let duration_len = conv.duration_minutes.map_or(0, |minutes| {
        3 + format_coarse_duration(minutes * 60).len() // " · " + duration
    });

    // Format: "  project · custom_title · model · msg_count · duration · tokens · timestamp · summary"
    let total_len = 2
        + project.len()
        + 3
        + custom_title_len
        + model_len
        + msg_count_len
        + duration_len
        + 3
        + tokens_len
        + timestamp_len
        + 3
        + summary.len();

    total_len <= terminal_width as usize
}

#[derive(Clone, Copy, Debug)]
pub struct ViewLayoutRects {
    pub header: Rect,
    pub content: Rect,
    pub status: Rect,
}

pub fn view_layout_rects(area: Rect, app: &App, state: &ViewState) -> ViewLayoutRects {
    let status_height = if state.search_mode == ViewSearchMode::Typing {
        2
    } else {
        1
    };
    let header = state.header.as_ref();
    let has_summary = header.is_some_and(|header| header.summary.is_some());
    let fits_single_line = header.is_some_and(|header| {
        let dates = header_dates(header, state, app.today(), app.clock().zone());
        header_fits_single_line(header, &dates, area.width)
    });
    let header_height = if has_summary && !fits_single_line {
        3
    } else {
        2
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height),
            Constraint::Min(1),
            Constraint::Length(status_height),
        ])
        .split(area);

    ViewLayoutRects {
        header: chunks[0],
        content: chunks[1],
        status: chunks[2],
    }
}

/// Render the view mode (conversation viewer)
fn render_view_mode(frame: &mut Frame, app: &App, state: &ViewState) {
    let layout = view_layout_rects(frame.area(), app, state);

    render_view_header(frame, app, state, layout.header);
    render_view_content(frame, state, layout.content, app.clock().now());

    if state.search_mode == ViewSearchMode::Typing {
        let [line, bar] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(layout.status);
        render_search_input(frame, state, line);
        render_view_status_bar(frame, app, state, bar);
    } else {
        render_view_status_bar(frame, app, state, layout.status);
    }

    // Render dialog overlay if active
    match app.dialog_mode() {
        DialogMode::ConfirmDelete { session } => {
            render_confirm_dialog(frame, app, session, layout.status);
        }
        DialogMode::ExportMenu { selected } => render_export_menu(frame, *selected, false),
        DialogMode::YankMenu { selected } => render_export_menu(frame, *selected, true),
        DialogMode::Help { scroll } => {
            render_help_overlay(
                frame,
                true,
                app.is_single_file_mode(),
                false,
                false,
                app.keys(),
                *scroll,
            );
        }
        DialogMode::SemanticDebug => render_semantic_debug_popup(frame, app),
        DialogMode::ActiveFilters => render_active_filters_popup(frame, app),
        DialogMode::Rename { input, cursor, .. } => render_rename_dialog(frame, input, *cursor),
        DialogMode::ActionsMenu { selected, .. } => render_actions_menu(frame, app, *selected),
        DialogMode::None => {}
    }
}

fn render_view_header(frame: &mut Frame, app: &App, state: &ViewState, area: Rect) {
    let conv = state.header.as_ref();

    let (
        project,
        custom_title,
        model,
        msg_count,
        duration,
        tokens,
        timestamp,
        summary,
        fits_single,
    ) = if let Some(conv) = conv {
        let project = conv.project_name.as_deref().unwrap_or("Unknown");
        let custom_title = conv.custom_title.clone();
        let model = conv.model.as_ref().map(|m| format_model_name(m));
        let msg_count = if conv.message_count == 1 {
            "1 message".to_string()
        } else {
            format!("{} messages", conv.message_count)
        };
        let duration = conv
            .duration_minutes
            .map(|minutes| format_coarse_duration(minutes * 60));

        // Calculate header length to determine if long token format fits
        let custom_title_len = custom_title
            .as_ref()
            .map(|t| t.chars().count() + 3)
            .unwrap_or(0); // + " · "
        let model_len = model.as_ref().map(|m| m.len() + 3).unwrap_or(0); // + " · "
        let duration_len = duration.as_ref().map(|d| d.len() + 3).unwrap_or(0); // + " · "
        let timestamp = header_dates(conv, state, app.today(), app.clock().zone());
        let base_len = 2
            + project.len()
            + 3
            + custom_title_len
            + model_len
            + msg_count.len()
            + duration_len
            + 3
            + timestamp.width();

        let tokens = if conv.total_tokens > 0 {
            let long_form = format_tokens_long(conv.total_tokens);
            let short_form = format_tokens(conv.total_tokens);
            // Use long form if it fits (base + " · " + tokens <= width)
            if base_len + 3 + long_form.len() <= area.width as usize {
                Some(long_form)
            } else {
                Some(short_form)
            }
        } else {
            None
        };

        let fits = header_fits_single_line(conv, &timestamp, area.width);
        (
            project.to_string(),
            custom_title,
            model,
            msg_count,
            duration,
            tokens,
            timestamp,
            conv.summary.clone(),
            fits,
        )
    } else {
        // Fallback if parsing failed
        let project = state
            .conversation_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .to_string();
        (
            project,
            None,
            None,
            "".to_string(),
            None,
            None,
            "".to_string(),
            None,
            true,
        )
    };

    // Build header spans for metadata line
    let build_metadata_spans = |include_summary: bool| {
        let mut spans = vec![
            Span::raw("  "),
            Span::styled(
                project.clone(),
                Style::default().fg(rgb(th().accent)).bold(),
            ),
        ];

        // Add custom title if present
        if let Some(ref t) = custom_title {
            spans.push(Span::raw(" · "));
            spans.push(Span::styled(
                t.clone(),
                Style::default().fg(rgb(th().custom_title)), // Warm gold
            ));
        }

        // Add model if present
        if let Some(ref m) = model {
            spans.push(Span::raw(" · "));
            spans.push(Span::styled(
                m.clone(),
                Style::default().fg(rgb(th().model_color)),
            ));
        }

        spans.push(Span::raw(" · "));
        spans.push(Span::styled(
            msg_count.clone(),
            Style::default().fg(rgb(th().text_secondary)),
        ));

        // Add conversation duration if present
        if let Some(ref d) = duration {
            spans.push(Span::raw(" · "));
            spans.push(Span::styled(
                d.clone(),
                Style::default().fg(rgb(th().duration_color)),
            ));
        }

        // Add tokens if present
        if let Some(ref t) = tokens {
            spans.push(Span::raw(" · "));
            spans.push(Span::styled(
                t.clone(),
                Style::default().fg(rgb(th().text_secondary)),
            ));
        }

        spans.push(Span::raw(" · "));
        spans.push(Span::styled(
            timestamp.clone(),
            Style::default().fg(rgb(th().text_secondary)),
        ));

        // Add summary if requested
        if include_summary && let Some(ref s) = summary {
            spans.push(Span::raw(" · "));
            spans.push(Span::styled(
                s.clone(),
                Style::default().fg(rgb(th().header_summary)),
            ));
        }

        spans
    };

    // Build header lines
    let lines = if fits_single && summary.is_some() {
        // Single line with summary
        vec![Line::from(build_metadata_spans(true))]
    } else {
        // Two lines (or single line without summary)
        let mut lines = vec![Line::from(build_metadata_spans(false))];

        // Add summary on second line if available
        if let Some(summary_text) = summary {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(summary_text, Style::default().fg(rgb(th().header_summary))),
            ]));
        }
        lines
    };

    let header = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(rgb(th().border))),
    );

    frame.render_widget(header, area);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GutterMark {
    /// Message navigation is off: no gutter column at all.
    Hidden,
    Clear,
    Focused,
    /// A row between the focused call's input and its result.
    FocusedGap,
    /// A row of the focused message outside its focused call, part of a
    /// call or block.
    RestOfMessage,
}

/// The rows message navigation marks, found once per frame.
enum GutterMarks<'a> {
    Hidden,
    Clear,
    Focus {
        message: std::ops::Range<usize>,
        inside: FocusInsideMessage<'a>,
    },
}

/// The rows the `▌` marks inside the focused message.
enum FocusInsideMessage<'a> {
    WholeMessage,
    Call(&'a CallRange),
    /// The rows of the focused part of a call, block of the message's text,
    /// or list item.
    FocusedRows(std::ops::Range<usize>),
}

impl<'a> GutterMarks<'a> {
    fn of(state: &'a ViewState) -> Self {
        if !state.message_nav_active {
            return Self::Hidden;
        }
        let Some(message) = state
            .focus
            .and_then(|focus| state.message_ranges.get(focus.message_index))
        else {
            return Self::Clear;
        };
        let call = state
            .focused_call()
            .and_then(|call| state.call_ranges.get(call));
        let inside = match (call, state.focused_call_part(), state.focused_text()) {
            (_, Some((_, part)), _) => FocusInsideMessage::FocusedRows(part.rows()),
            (Some(call), None, _) => FocusInsideMessage::Call(call),
            (None, _, Some(text)) => FocusInsideMessage::FocusedRows(text.rows),
            (None, _, None) => FocusInsideMessage::WholeMessage,
        };
        Self::Focus {
            message: message.rows(),
            inside,
        }
    }

    fn mark(&self, line_idx: usize) -> GutterMark {
        let inside = match self {
            Self::Hidden => return GutterMark::Hidden,
            Self::Clear => return GutterMark::Clear,
            Self::Focus { message, .. } if !message.contains(&line_idx) => {
                return GutterMark::Clear;
            }
            Self::Focus { inside, .. } => inside,
        };
        match inside {
            FocusInsideMessage::WholeMessage => GutterMark::Focused,
            FocusInsideMessage::Call(call) if call.contains_line(line_idx) => GutterMark::Focused,
            FocusInsideMessage::Call(call) if call.input_to_result_gap().contains(&line_idx) => {
                GutterMark::FocusedGap
            }
            FocusInsideMessage::FocusedRows(rows) if rows.contains(&line_idx) => {
                GutterMark::Focused
            }
            FocusInsideMessage::Call(_) | FocusInsideMessage::FocusedRows(_) => {
                GutterMark::RestOfMessage
            }
        }
    }
}

fn gutter_span(mark: GutterMark) -> Span<'static> {
    let (glyph, color) = match mark {
        GutterMark::Hidden => return Span::raw(""),
        GutterMark::Clear => return Span::raw("  "),
        GutterMark::Focused => ("▌ ", th().accent),
        GutterMark::FocusedGap => ("▏ ", th().accent),
        GutterMark::RestOfMessage => ("▏ ", th().text_muted),
    };
    Span::styled(glyph, Style::default().fg(rgb(color)))
}

/// `spans`, a row the `▌` marks, with `background` under every cell from
/// `column` on that has no background of its own, padded with it to `width`
/// columns.
fn with_background_from(
    spans: Vec<Span<'static>>,
    column: usize,
    width: usize,
    background: Color,
) -> Vec<Span<'static>> {
    let under = |style: Style| match style.bg {
        Some(_) => style,
        None => style.bg(background),
    };
    let mut tinted = Vec::with_capacity(spans.len() + 2);
    let mut used = 0;
    for span in spans {
        let span_width = span.width();
        if used >= column {
            let style = under(span.style);
            tinted.push(span.style(style));
        } else if used + span_width <= column {
            tinted.push(span);
        } else {
            let (before, after) = split_at_column(&span.content, column - used);
            tinted.push(Span::styled(before, span.style));
            tinted.push(Span::styled(after, under(span.style)));
        }
        used += span_width;
    }
    if used < width {
        tinted.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(background),
        ));
    }
    tinted
}

/// `text` split where its first `columns` columns end. A wide character
/// truncated by that column starts the second part.
fn split_at_column(text: &str, columns: usize) -> (String, String) {
    let mut used = 0;
    let cut = text
        .char_indices()
        .find(|&(_, character)| {
            used += UnicodeWidthChar::width(character).unwrap_or(0);
            used > columns
        })
        .map_or(text.len(), |(index, _)| index);
    (text[..cut].to_owned(), text[cut..].to_owned())
}

/// The open session's rows, drawn at `now` on the list's clock.
fn render_view_content(frame: &mut Frame, state: &ViewState, area: Rect, now: Moment) {
    let visible_height = area.height as usize;
    let visible_rows = state.scroll_offset..state.scroll_offset + visible_height;
    let highlights = match_highlights(state, visible_rows);
    let gutter_marks = GutterMarks::of(state);
    let content_column = viewer::content_area_column(state.show_timing);

    let visible_lines: Vec<Line> = state
        .rendered_lines
        .iter()
        .enumerate()
        .skip(state.scroll_offset)
        .take(visible_height)
        .map(|(line_idx, rendered)| {
            let mark = gutter_marks.mark(line_idx);
            let mut spans: Vec<Span> = vec![gutter_span(mark)];

            if let Some(row_highlights) = highlights.get(&line_idx) {
                spans.extend(highlight_line_matches(rendered, row_highlights));
            } else {
                spans.extend(
                    rendered
                        .spans
                        .iter()
                        .map(|(text, style)| styled_span(text, style)),
                );
            }

            let is_hovered = rendered
                .tool_output_id
                .as_ref()
                .is_some_and(|id| state.hovered_tool_output.as_ref() == Some(id));
            if is_hovered {
                let used_width: usize = spans
                    .iter()
                    .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                    .sum();
                let padding = (area.width as usize).saturating_sub(used_width);
                if padding > 0 {
                    spans.push(Span::styled(
                        " ".repeat(padding),
                        Style::default().bg(rgb(th().selection_bg)),
                    ));
                }
            } else if mark == GutterMark::Focused {
                spans = with_background_from(
                    spans,
                    content_column,
                    area.width as usize,
                    rgb(th().focus_bg),
                );
            }

            let mut line = Line::from(spans);
            if is_hovered {
                line = line.style(Style::default().bg(rgb(th().selection_bg)));
            }

            line
        })
        .collect();

    let content = Paragraph::new(visible_lines);
    frame.render_widget(content, area);

    if let Some(badge) = new_messages_badge(state, visible_height, now)
        && area.height > 0
    {
        let badge_area = Rect {
            x: area.x,
            y: area.bottom() - 1,
            width: (UnicodeWidthStr::width(badge.as_str()) as u16).min(area.width),
            height: 1,
        };
        // The terminal's own background, not whatever the row beneath set
        // (a hovered row's selection color).
        let style = Style::default().fg(rgb(th().session_id)).bg(Color::Reset);
        frame.render_widget(Paragraph::new(badge).style(style), badge_area);
    }
}

/// `[2476/4503]`, the top row and the row count, each at least 4 wide so the
/// bar keeps its place while scrolling. With the timing column shown, the
/// day of the top row joins them: `[2476/4503 Oct 03]`. The row count is a
/// part of its own, so it can take its own color.
struct ScrollPosition {
    before_total: String,
    total: String,
    after_total: String,
}

impl std::fmt::Display for ScrollPosition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}{}{}",
            self.before_total, self.total, self.after_total
        )
    }
}

/// The scroll position of `state`, a top row's day in `zone` dated relative
/// to `today`.
fn scroll_position(state: &ViewState, today: NaiveDate, zone: Zone) -> ScrollPosition {
    let total = state.total_lines.max(1).to_string();
    let width = total.len().max(4);
    let top = state.scroll_offset + 1;
    let padding = " ".repeat(width - total.len());
    let after_total = match state
        .show_timing
        .then(|| top_row_day(state, today, zone))
        .flatten()
    {
        Some(day) => format!(" {day}]{padding}"),
        None => format!("{padding}]"),
    };
    ScrollPosition {
        before_total: format!("[{top:>width$}/"),
        total,
        after_total,
    }
}

/// `  ↓ N new  `, the messages a refresh added below a reader at the bottom,
/// while the refresh's highlight lasts and the view is still at the bottom.
fn new_messages_badge(state: &ViewState, viewport_height: usize, now: Moment) -> Option<String> {
    let highlight = state
        .count_highlight
        .filter(|highlight| now < highlight.until)?;
    let count = highlight.arrived_below?;
    state
        .is_at_bottom(viewport_height)
        .then(|| format!("  ↓ {count} new  "))
}

/// The day in `zone` of the row at the top of the view, `Oct 03`, with the
/// year when it differs from `today`'s.
fn top_row_day(state: &ViewState, today: NaiveDate, zone: Zone) -> Option<String> {
    let day = day_at_line(
        &state.parsed_conversation,
        &state.message_ranges,
        state.scroll_offset,
        zone,
    )?;
    Some(short_date(day, today))
}

fn render_view_status_bar(frame: &mut Frame, app: &App, state: &ViewState, area: Rect) {
    match app.bar_status() {
        Some(BarStatus::Activity(status)) => {
            render_activity_status(frame, &status, area);
            return;
        }
        Some(BarStatus::Message(message)) => {
            render_status_message(frame, &message, Color::Green, area);
            return;
        }
        None => {}
    }

    let scroll_pos = scroll_position(state, app.today(), app.clock().zone());
    let scroll_pos_style = Style::default().fg(rgb(th().text_secondary));
    let total_style = if state
        .count_highlight
        .is_some_and(|highlight| app.clock().now() < highlight.until)
    {
        Style::default().fg(rgb(th().session_id))
    } else {
        scroll_pos_style
    };

    let label_style = Style::default().fg(rgb(th().text_muted));

    // Fixed-width status labels to prevent jumping when toggling
    let tools_status = state.tool_display.status_label();
    let thinking_status = if state.show_thinking { "on " } else { "off" };
    let timing_status = if state.show_timing { "on " } else { "off" };
    let mode_cell = [
        hint_spans(
            app,
            KeyCode::Char('t'),
            None,
            "t",
            format!("ools·{} ", tools_status),
        ),
        hint_spans(
            app,
            KeyCode::Char('T'),
            None,
            "T",
            format!("hink·{} ", thinking_status),
        ),
        hint_spans(
            app,
            KeyCode::Char('i'),
            None,
            "i",
            format!("nfo·{}", timing_status),
        ),
    ];

    let mut spans = vec![
        Span::raw("  "),
        Span::styled(scroll_pos.before_total, scroll_pos_style),
        Span::styled(scroll_pos.total, total_style),
        Span::styled(scroll_pos.after_total, scroll_pos_style),
        Span::raw("  "),
    ];
    match app.view_mode_cell_status_text() {
        // The status takes the modes' columns, so `│` and the keys keep
        // theirs.
        Some(status) => {
            let width = mode_cell.as_flattened().iter().map(Span::width).sum();
            spans.push(Span::styled(
                format!("{status:<width$}"),
                Style::default().fg(rgb(th().text_secondary)),
            ));
        }
        None => spans.extend(mode_cell.into_iter().flatten()),
    }
    spans.extend([
        Span::raw("  "),
        Span::styled("│", label_style),
        Span::raw("  "),
    ]);

    if state.search_mode != ViewSearchMode::Off {
        let used: usize = spans.iter().map(Span::width).sum();
        let room = (area.width as usize).saturating_sub(used);
        spans.extend(view_search_spans(app, state, room));
    } else {
        spans.extend(
            [
                hint_spans(app, HELP_KEY, None, "?", "help  "),
                hint_spans(app, KeyCode::Char('/'), None, "/", "search  "),
                hint_spans(app, KeyCode::Char('e'), None, "e", "xport  "),
                hint_spans(app, KeyCode::Char('y'), None, "y", "ank  "),
                hint_spans(
                    app,
                    ctrl('x'),
                    Some(UserAction::ActionsMenu),
                    ACTIONS_KEY,
                    " actions  ",
                ),
                hint_spans(app, KeyCode::Char('q'), None, "q", "uit  "),
                hint_spans(
                    app,
                    ctrl('r'),
                    Some(UserAction::RefreshSession),
                    REFRESH_KEY,
                    " refresh",
                ),
            ]
            .into_iter()
            .flatten(),
        );
    }

    let status_line = Line::from(spans);
    let status = Paragraph::new(status_line).style(Style::default().bg(rgb(th().status_bar_bg)));
    frame.render_widget(status, area);
}

/// The fewest columns the viewer's status bar truncates the query to; a
/// narrower bar drops the query with its label.
const MIN_BAR_QUERY_WIDTH: usize = 8;

/// The search's part of the viewer's status bar, at most `width` columns
/// wide: the label and query while the search line is closed, the count of
/// stops once its search returned with `n` and `N`, the key to the other
/// kind of query, and `Esc`. Where they don't fit, the key to the other kind
/// is dropped first, then the query is truncated, then dropped with its
/// label below [`MIN_BAR_QUERY_WIDTH`] columns, then `n` and `N` are
/// dropped. The count and `Esc` stay.
fn view_search_spans(app: &App, state: &ViewState, width: usize) -> Vec<Span<'static>> {
    let kind = QueryKind::of(&state.search_query);
    let secondary = Style::default().fg(rgb(th().text_secondary));
    let stops = &state.search_stops;
    let count = app.view_search_status_text().or_else(|| {
        stops.rule.map(|_| {
            let stop_number = stops.current_index().map_or(0, |index| index + 1);
            format!("{stop_number}/{}", stops.stops.len())
        })
    });
    let label = hint_spans(
        app,
        KeyCode::Char('/'),
        None,
        "/",
        format!(" {}: ", kind.label()),
    );
    let count_spans: Vec<Span<'static>> = count
        .iter()
        .map(|count| Span::styled(format!("{count}  "), secondary))
        .collect();
    let next_and_prev = [
        hint_spans(
            app,
            KeyCode::Char('n'),
            Some(UserAction::StepBetweenStops),
            "n",
            "ext  ",
        ),
        hint_spans(
            app,
            KeyCode::Char('N'),
            Some(UserAction::StepBetweenStops),
            "N",
            "prev  ",
        ),
    ];
    let toggle = hint_spans(
        app,
        KeyCode::BackTab,
        None,
        "Shift+Tab",
        format!(" {}  ", kind.other().label()),
    );
    let esc = hint_spans(app, KeyCode::Esc, None, "Esc", " clear");
    let width_of = |spans: &[Span]| spans.iter().map(Span::width).sum::<usize>();
    let query_gap = 2;

    let mut query =
        (state.search_mode == ViewSearchMode::Active).then(|| state.search_query.clone());
    let mut shows_next_and_prev = count.is_some();
    let total = |query: &Option<String>, shows_next_and_prev: bool, shows_toggle: bool| {
        query.as_ref().map_or(0, |query| {
            width_of(&label) + UnicodeWidthStr::width(query.as_str()) + query_gap
        }) + width_of(&count_spans)
            + if shows_next_and_prev {
                width_of(next_and_prev.as_flattened())
            } else {
                0
            }
            + if shows_toggle { width_of(&toggle) } else { 0 }
            + width_of(&esc)
    };
    let shows_toggle = total(&query, shows_next_and_prev, true) <= width;
    if !shows_toggle && let Some(shown) = &query {
        let room = width.saturating_sub(
            total(&None, shows_next_and_prev, false) + width_of(&label) + query_gap,
        );
        query = (room >= MIN_BAR_QUERY_WIDTH).then(|| simple_truncate(shown, room));
    }
    if total(&query, shows_next_and_prev, shows_toggle) > width {
        shows_next_and_prev = false;
    }

    let mut spans = Vec::new();
    if let Some(query) = query {
        spans.extend(label);
        spans.push(Span::styled(
            format!("{query}  "),
            Style::default().fg(rgb(th().text_primary)),
        ));
    }
    spans.extend(count_spans);
    if shows_next_and_prev {
        spans.extend(next_and_prev.into_iter().flatten());
    }
    if shows_toggle {
        spans.extend(toggle);
    }
    spans.extend(esc);
    spans
}

/// The search line: the query's label, the query with the cursor after it,
/// and for a words query the hint at the line's end.
fn render_search_input(frame: &mut Frame, state: &ViewState, area: Rect) {
    let kind = QueryKind::of(&state.search_query);
    let prefix = format!("  {}: ", kind.label());
    let prefix_width = UnicodeWidthStr::width(prefix.as_str());
    let query_width = UnicodeWidthStr::width(state.search_query.as_str());
    let hint = match kind {
        QueryKind::Words => EXACT_HINT,
        QueryKind::Exact => "",
    };
    let hint_width = UnicodeWidthStr::width(hint);
    let padding = (area.width as usize).saturating_sub(prefix_width + query_width + hint_width + 1);
    let shown_hint = if padding > 0 { hint } else { "" };
    let input_line = Line::from(vec![
        Span::styled(prefix, Style::default().fg(rgb(th().text_secondary))),
        Span::styled(
            state.search_query.clone(),
            Style::default().fg(rgb(th().text_primary)),
        ),
        Span::raw(" ".repeat(padding)),
        Span::styled(shown_hint, Style::default().fg(rgb(th().text_muted))),
    ]);

    let input = Paragraph::new(input_line).style(Style::default().bg(rgb(th().status_bar_bg)));
    frame.render_widget(input, area);

    let max_x = area.x + area.width.saturating_sub(1);
    let cursor_column = (prefix_width + query_width).min(u16::MAX as usize) as u16;
    let cursor_x = (area.x + cursor_column).min(max_x);
    frame.set_cursor_position(Position::new(cursor_x, area.y));
}

/// One term's part of a row: the bytes it covers in the row's text, and
/// whether it is on the line of the stop `n`/`N` sit on.
struct RowHighlight {
    bytes: Range<usize>,
    is_current: bool,
}

/// The highlights of each row in `rows` that a term of the search covers,
/// by row, once the search's stops arrived.
fn match_highlights(state: &ViewState, rows: Range<usize>) -> HashMap<usize, Vec<RowHighlight>> {
    let mut highlights: HashMap<usize, Vec<RowHighlight>> = HashMap::new();
    if state.search_mode == ViewSearchMode::Off || state.search_stops.rule.is_none() {
        return highlights;
    }
    let query = StopQuery::parse(&state.search_query);
    if !query.has_terms() {
        return highlights;
    }
    let current = state.current_stop_rows.clone().unwrap_or(0..0);
    for range in viewer::term_highlights(
        &state.rendered_lines,
        rows,
        viewer::row_content_column(state.show_timing),
        &query.finder(),
    ) {
        highlights.entry(range.row).or_default().push(RowHighlight {
            is_current: current.contains(&range.row),
            bytes: range.bytes,
        });
    }
    highlights
}

/// The row's spans with `highlights`, byte ranges of the row's text in
/// order, drawn over them: a highlight can cross span boundaries.
fn highlight_line_matches(
    rendered: &RenderedLine,
    highlights: &[RowHighlight],
) -> Vec<Span<'static>> {
    let full_text = rendered.text();
    let match_byte_ranges: Vec<(usize, usize, Style)> = highlights
        .iter()
        .map(|highlight| {
            let style = if highlight.is_current {
                Style::default().bg(Color::Yellow).fg(Color::Black)
            } else {
                Style::default()
                    .bg(rgb(th().search_match_bg))
                    .fg(Color::Black)
            };
            (highlight.bytes.start, highlight.bytes.end, style)
        })
        .collect();

    // Build output spans by walking through original spans and splitting at match boundaries
    let mut result: Vec<Span<'static>> = Vec::new();
    let mut match_idx = 0;
    let mut global_offset: usize = 0;

    for (text, style) in &rendered.spans {
        let span_start = global_offset;
        let span_end = global_offset + text.len();
        let base_style = build_style(style);
        let mut pos = span_start;

        while pos < span_end {
            // Skip past matches that are entirely before our position
            while match_idx < match_byte_ranges.len() && match_byte_ranges[match_idx].1 <= pos {
                match_idx += 1;
            }

            if match_idx < match_byte_ranges.len() {
                let (ms, me, match_style) = match_byte_ranges[match_idx];
                if pos >= ms && pos < me {
                    // Inside a match
                    let end = me.min(span_end);
                    result.push(Span::styled(full_text[pos..end].to_string(), match_style));
                    pos = end;
                } else if ms < span_end {
                    // There's a match starting within this span, emit text before it
                    let end = ms.min(span_end);
                    if end > pos {
                        result.push(Span::styled(full_text[pos..end].to_string(), base_style));
                    }
                    pos = end;
                } else {
                    // No more matches in this span
                    result.push(Span::styled(
                        full_text[pos..span_end].to_string(),
                        base_style,
                    ));
                    pos = span_end;
                }
            } else {
                // No more matches at all
                result.push(Span::styled(
                    full_text[pos..span_end].to_string(),
                    base_style,
                ));
                pos = span_end;
            }
        }

        global_offset = span_end;
    }

    result
}

fn build_style(style: &LineStyle) -> Style {
    let mut s = Style::default();
    if let Some((r, g, b)) = style.fg {
        s = s.fg(Color::Rgb(r, g, b));
    }
    if style.bold {
        s = s.bold();
    }
    if style.italic {
        s = s.italic();
    }
    if style.dimmed {
        s = s.fg(rgb(th().text_muted));
    }
    s
}

fn styled_span(text: &str, style: &LineStyle) -> Span<'static> {
    Span::styled(text.to_string(), build_style(style))
}

fn render_search_bar(frame: &mut Frame, app: &App, area: Rect) {
    let status_text = app.list_count_text();

    let prompt_style = Style::default().fg(rgb(th().accent));
    let (mut prompt_spans, mut prefix_width) = if app.workspace_filter() {
        (
            vec![
                Span::raw(" "),
                Span::styled("Project", Style::default().fg(rgb(th().text_muted))),
                Span::raw(" "),
                Span::styled("\u{276F} ", prompt_style),
            ],
            11,
        )
    } else {
        (
            vec![Span::raw(" "), Span::styled("\u{276F} ", prompt_style)],
            3,
        )
    };

    let kind = (!app.query().is_empty() && app.list_search_mode() == ListSearchMode::Lexical)
        .then(|| QueryKind::of(app.query()));
    if let Some(kind) = kind {
        let label = format!("{}: ", kind.label());
        prefix_width += UnicodeWidthStr::width(label.as_str());
        prompt_spans.push(Span::styled(
            label,
            Style::default().fg(rgb(th().text_secondary)),
        ));
    }

    let status_style = if app.is_loading() {
        Style::default().fg(rgb(th().accent))
    } else {
        Style::default().fg(rgb(th().text_muted))
    };
    let available = area.width as usize;
    let min_gap = usize::from(available > prefix_width);
    let right_budget = available.saturating_sub(prefix_width + min_gap);
    let rendered_status = simple_truncate(&status_text, right_budget);
    let status_width = UnicodeWidthStr::width(rendered_status.as_str());
    let hint = format!("{EXACT_HINT}   ");
    let hint_width = UnicodeWidthStr::width(hint.as_str());
    // Dropped rather than truncated where the bar is narrow, as the filter
    // cue is.
    let hint_fits = kind == Some(QueryKind::Words)
        && right_budget > status_width + hint_width + UnicodeWidthStr::width(app.query());
    let hint_width = if hint_fits { hint_width } else { 0 };
    // The count alone cannot say whether it counts the whole history, and the
    // filters are too wide to sit here, so this cues the key that lists them.
    // Dropped rather than cut where the bar is narrow, as the transient
    // semantic status is.
    let cue_fits = app.has_active_filters()
        && right_budget >= hint_width + status_width + UnicodeWidthStr::width(FILTER_CUE);
    let right_width = hint_width
        + status_width
        + if cue_fits {
            UnicodeWidthStr::width(FILTER_CUE)
        } else {
            0
        }
        + usize::from(!rendered_status.is_empty());
    let query_budget = available.saturating_sub(prefix_width + right_width + min_gap);
    let rendered_query = simple_truncate(app.query(), query_budget);
    let query_width = UnicodeWidthStr::width(rendered_query.as_str());
    let padding = available.saturating_sub(prefix_width + query_width + right_width);

    let query_style = if app.is_session_id_query() {
        Style::default().fg(rgb(th().session_id))
    } else {
        Style::default()
    };
    let mut spans = prompt_spans;
    spans.extend([
        Span::styled(rendered_query, query_style),
        Span::raw(" ".repeat(padding)),
    ]);
    if hint_fits {
        spans.push(Span::styled(
            hint,
            Style::default().fg(rgb(th().text_muted)),
        ));
    }
    spans.push(Span::styled(rendered_status, status_style));
    if cue_fits {
        spans.push(Span::styled(
            " · ",
            Style::default().fg(rgb(th().text_muted)),
        ));
        spans.extend(hint_spans(app, ctrl('l'), None, "^L", " filters"));
    }
    spans.push(Span::raw(" "));
    let search_line = Line::from(spans);

    let input = Paragraph::new(search_line).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(rgb(th().border))),
    );

    frame.render_widget(input, area);

    if area.width > prefix_width as u16 {
        let cursor_offset: u16 = app
            .query()
            .chars()
            .take(app.cursor_pos())
            .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
            .sum::<usize>()
            .min(query_budget)
            .min(u16::MAX as usize) as u16;
        let max_x = area
            .x
            .saturating_add(prefix_width as u16)
            .saturating_add(query_budget.min(u16::MAX as usize) as u16);
        let cursor_x = (area.x + prefix_width as u16)
            .saturating_add(cursor_offset)
            .min(max_x)
            .min(area.x + area.width.saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, area.y));
    }
}

fn centered_modal_area(area: Rect, preferred_width: u16, preferred_height: u16) -> Rect {
    let width = preferred_width.min(area.width);
    let height = preferred_height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

/// `Delete "<title>"? (y/n)` for the session at `session`, its title
/// truncated to fit `area`.
fn render_confirm_dialog(frame: &mut Frame, app: &App, session: &Path, area: Rect) {
    const QUESTION_START: &str = "Delete \"";
    const QUESTION_END: &str = "\"? ";
    const ANSWERS: &str = "(y/n)";
    let title = app.listed_title(session);
    let title_width = usize::from(area.width)
        .saturating_sub(1 + QUESTION_START.width() + QUESTION_END.width() + ANSWERS.width());
    let question = format!(
        "{QUESTION_START}{}{QUESTION_END}",
        simple_truncate(&title, title_width)
    );
    let prompt = Line::from(vec![
        Span::raw(" "),
        Span::styled(question, Style::default().fg(Color::Yellow)),
        Span::styled(ANSWERS, Style::default().fg(rgb(th().text_secondary))),
    ]);
    let paragraph = Paragraph::new(prompt);
    frame.render_widget(paragraph, area);
}

/// The `Ctrl+X` menu in the export menu's frame. Each action's key letter is
/// in the accent colour, as the status bar marks a key inside its word; an
/// unavailable or loading action is in the disabled grey.
fn render_actions_menu(frame: &mut Frame, app: &App, selected: Option<SessionAction>) {
    let menu_area = actions_menu::area(frame.area());
    frame.render_widget(Clear, menu_area);
    let background = Block::default().style(Style::default().bg(rgb(th().overlay_bg)));
    frame.render_widget(background, menu_area);
    let block = Block::default()
        .title(" Actions ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(th().accent)));
    let inner = block.inner(menu_area);
    frame.render_widget(block, menu_area);
    if inner.is_empty() {
        return;
    }

    let rename_key = app.keys().rename.short_label();
    let mut lines: Vec<Line> = SessionAction::ALL
        .into_iter()
        .map(|action| {
            let availability = app.availability(UserAction::OnSession(action));
            let hint = match availability {
                ActionAvailability::Available if action == SessionAction::Rename => {
                    rename_key.as_str()
                }
                ActionAvailability::Waiting(wait) => wait.menu_reason(),
                ActionAvailability::Available
                | ActionAvailability::Unavailable
                | ActionAvailability::Queued
                | ActionAvailability::Loading => "",
            };
            actions_menu_line(
                action,
                Some(action) == selected,
                availability,
                hint,
                usize::from(inner.width),
            )
        })
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "  [Esc] Cancel",
        Style::default().fg(rgb(th().text_muted)),
    ));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// One action row, padded to `width` so the selected row's background spans
/// the menu, with `hint` (the action's direct key) at the right.
fn actions_menu_line(
    action: SessionAction,
    is_selected: bool,
    availability: ActionAvailability,
    hint: &str,
    width: usize,
) -> Line<'static> {
    let (word, letter, background) = if availability != ActionAvailability::Available {
        let disabled = Style::default().fg(rgb(th().dim_label));
        (disabled, disabled, th().overlay_bg)
    } else if is_selected {
        (
            Style::default().fg(rgb(th().text_primary)).bold(),
            Style::default().fg(rgb(th().accent)).bold(),
            th().selection_bg,
        )
    } else {
        (
            Style::default().fg(rgb(th().text_secondary)),
            Style::default().fg(rgb(th().accent)),
            th().overlay_bg,
        )
    };
    let label: Vec<char> = match availability {
        ActionAvailability::Loading => actions_menu::LOADING_LABEL,
        ActionAvailability::Available
        | ActionAvailability::Unavailable
        | ActionAvailability::Waiting(_)
        | ActionAvailability::Queued => action.label(),
    }
    .chars()
    .collect();
    let key_position = action.key_position();
    const MARKER_WIDTH: usize = 2;
    const RIGHT_MARGIN: usize = 2;
    let padding = width
        .saturating_sub(MARKER_WIDTH + label.len() + hint.width() + RIGHT_MARGIN)
        .max(1);
    let marker = if is_selected { "▶ " } else { "  " };
    let spans = vec![
        Span::styled(marker, Style::default().fg(rgb(th().accent)).bold()),
        Span::styled(label[..key_position].iter().collect::<String>(), word),
        Span::styled(label[key_position].to_string(), letter),
        Span::styled(label[key_position + 1..].iter().collect::<String>(), word),
        Span::raw(" ".repeat(padding)),
        Span::styled(hint.to_string(), Style::default().fg(rgb(th().text_muted))),
        Span::raw(" ".repeat(RIGHT_MARGIN)),
    ];
    Line::from(spans).style(Style::default().bg(rgb(background)))
}

fn render_rename_dialog(frame: &mut Frame, input: &str, cursor: usize) {
    let area = frame.area();
    let menu_width = area.width.saturating_sub(4).clamp(30, 70);
    let menu_height = 4;
    let menu_area = Rect {
        x: (area.width.saturating_sub(menu_width)) / 2,
        y: (area.height.saturating_sub(menu_height)) / 2,
        width: menu_width,
        height: menu_height,
    };

    frame.render_widget(Clear, menu_area);
    let background = Block::default().style(Style::default().bg(rgb(th().overlay_bg)));
    frame.render_widget(background, menu_area);

    let block = Block::default()
        .title(" Rename session ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(th().accent)));
    let inner = block.inner(menu_area);
    frame.render_widget(block, menu_area);

    let input_width = inner.width.saturating_sub(2) as usize;
    let display = simple_truncate(input, input_width);
    let lines = vec![
        Line::from(vec![
            Span::raw(" "),
            Span::styled(display, Style::default().fg(rgb(th().text_primary))),
        ]),
        Line::styled(
            " Enter save · Esc cancel",
            Style::default().fg(rgb(th().text_muted)),
        ),
    ];
    frame.render_widget(Paragraph::new(lines), inner);

    let cursor_offset: u16 = input
        .chars()
        .take(cursor)
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum::<usize>()
        .min(input_width) as u16;
    frame.set_cursor_position(Position::new(
        inner.x.saturating_add(1).saturating_add(cursor_offset),
        inner.y,
    ));
}

fn render_export_menu(frame: &mut Frame, selected: usize, is_yank: bool) {
    let title = if is_yank {
        "Copy to clipboard"
    } else {
        "Export to file"
    };
    let options = [
        "[1] Ledger (formatted)",
        "[2] Plain text",
        "[3] Markdown",
        "[4] JSONL (raw)",
    ];

    let area = frame.area();
    let menu_width = 35;
    let menu_height = options.len() as u16 + 4; // options + title + border + cancel hint

    let menu_area = centered_modal_area(area, menu_width, menu_height);

    // Clear the area behind the modal first
    frame.render_widget(Clear, menu_area);

    // Render background
    let background = Block::default().style(Style::default().bg(rgb(th().overlay_bg)));
    frame.render_widget(background, menu_area);

    // Render border
    let block = Block::default()
        .title(format!(" {} ", title))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(th().accent)));

    let inner = block.inner(menu_area);
    frame.render_widget(block, menu_area);

    // Render options
    let mut lines = Vec::new();
    for (i, opt) in options.iter().enumerate() {
        let style = if i == selected {
            Style::default().fg(rgb(th().accent)).bold()
        } else {
            Style::default().fg(rgb(th().text_primary))
        };
        let prefix = if i == selected { "▶ " } else { "  " };
        lines.push(Line::styled(format!("{}{}", prefix, opt), style));
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "  [Esc] Cancel",
        Style::default().fg(rgb(th().text_muted)),
    ));

    if inner.is_empty() {
        return;
    }

    let menu_content = Paragraph::new(lines);
    frame.render_widget(menu_content, inner);
}

/// The keys that switch a query between words and exact text, as the help
/// lists them.
const EXACT_TOGGLE_KEYS: &str = "Shift+Tab / Ctrl+/";
const EXACT_TOGGLE_HELP: &str = "Words / exact text (\")";

fn render_help_overlay(
    frame: &mut Frame,
    is_view_mode: bool,
    is_single_file_mode: bool,
    semantic_available: bool,
    has_active_filters: bool,
    keys: &KeyBindings,
    scroll: usize,
) {
    let exit_text = if is_single_file_mode {
        "Quit"
    } else {
        "Back to list"
    };

    let shortcuts: Vec<(String, &str)> = if is_view_mode {
        vec![
            ("j / ↓".into(), "Scroll down"),
            ("k / ↑".into(), "Scroll up"),
            ("Wheel".into(), "Scroll"),
            ("Click".into(), "Expand / collapse tool row"),
            ("J / ]".into(), "Next message / call / part / block"),
            ("K / [".into(), "Previous message / call / part / block"),
            ("Enter".into(), "Expand / collapse run or call"),
            ("→".into(), "Expand run or call; enter call or blocks"),
            ("←".into(), "Collapse / leave part, call, run or block"),
            ("d / Ctrl+D".into(), "Half page down"),
            ("u / Ctrl+U".into(), "Half page up"),
            ("g / Home".into(), "Jump to top"),
            ("G / End".into(), "Jump to bottom"),
            ("/".into(), "Search"),
            ("n / N".into(), "Next / prev match"),
            (EXACT_TOGGLE_KEYS.into(), EXACT_TOGGLE_HELP),
            ("t".into(), "Cycle tools: off/trunc/full"),
            ("T".into(), "Toggle thinking"),
            ("i".into(), "Toggle timing"),
            ("e".into(), "Export to file"),
            ("y".into(), "Copy message / call / part / block, or menu"),
            ("p".into(), "Show file path"),
            ("Y".into(), "Copy path"),
            ("I".into(), "Copy session ID"),
            ("Ctrl+X".into(), ACTIONS_HELP),
            (keys.rename.help_label(), "Rename"),
            ("Ctrl+R".into(), "Refresh the session"),
            ("q / Esc".into(), exit_text),
            ("Ctrl+C".into(), "Quit"),
        ]
    } else {
        let mut shortcuts = vec![
            ("↑ / ↓".into(), "Move selection"),
            ("← / →".into(), "Move cursor"),
            ("Ctrl+P / N".into(), "Move selection"),
            ("Wheel".into(), "Scroll the list"),
            ("Click".into(), "Open conversation"),
            ("Ctrl+D".into(), "Half page down"),
            ("Ctrl+U".into(), "Kill to start of line"),
            ("Ctrl+K".into(), "Kill to end of line"),
            ("PgUp / PgDn".into(), "Jump by page"),
            ("Home / End".into(), "Jump to first/last"),
            ("Tab".into(), "Toggle scope (All/Project)"),
            (EXACT_TOGGLE_KEYS.into(), EXACT_TOGGLE_HELP),
        ];
        if semantic_available {
            shortcuts.push(("Ctrl+T".into(), "Toggle semantic search"));
            shortcuts.push(("Ctrl+S".into(), "Semantic details"));
        }
        if has_active_filters {
            shortcuts.push(("Ctrl+L".into(), "List active filters"));
        }
        shortcuts.extend([
            ("Enter".into(), "Open viewer"),
            ("Ctrl+O".into(), "Select and exit"),
            ("Ctrl+W".into(), "Delete word"),
            ("Ctrl+X".into(), ACTIONS_HELP),
            (keys.rename.help_label(), "Rename"),
            ("Ctrl+R".into(), "Refresh the list"),
            ("Esc".into(), "Clear search, or quit"),
            ("Ctrl+C".into(), "Quit"),
        ]);
        shortcuts
    };

    let title = " Shortcuts ";

    let area = frame.area();
    // Calculate dimensions based on content (use chars().count() for Unicode)
    let max_key_len = shortcuts
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let max_action_len = shortcuts
        .iter()
        .map(|(_, a)| a.chars().count())
        .max()
        .unwrap_or(0);
    // Padding: 2 chars left + key + " │ " (3) + action + 2 chars right
    let menu_width = (max_key_len + max_action_len + 11) as u16;
    // Height: 1 top padding + shortcuts + 1 bottom padding + 2 border
    let menu_height = shortcuts.len() as u16 + 4;

    let menu_area = centered_modal_area(area, menu_width, menu_height);

    // Clear the area behind the modal
    frame.render_widget(Clear, menu_area);

    // Render background
    let background = Block::default().style(Style::default().bg(rgb(th().overlay_bg)));
    frame.render_widget(background, menu_area);

    // Render border
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(rgb(th().accent)));

    let inner = block.inner(menu_area);
    frame.render_widget(block, menu_area);

    if inner.is_empty() {
        return;
    }

    let content_height = inner.height as usize;
    let indicator_needed = shortcuts.len() > content_height;
    let shortcut_rows = if indicator_needed {
        content_height.saturating_sub(1)
    } else {
        content_height
    };
    let max_scroll = shortcuts.len().saturating_sub(shortcut_rows);
    let scroll = scroll.min(max_scroll);

    let mut lines = Vec::new();
    if !indicator_needed {
        lines.extend(
            (0..content_height.saturating_sub(shortcuts.len()) / 2).map(|_| Line::from("")),
        );
    }
    for (key, action) in shortcuts.iter().skip(scroll).take(shortcut_rows) {
        let key_padding = max_key_len - key.chars().count();
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                format!("{}{}", key, " ".repeat(key_padding)),
                Style::default().fg(rgb(th().accent)),
            ),
            Span::styled(" │ ", Style::default().fg(rgb(th().border))),
            Span::styled(
                action.to_string(),
                Style::default().fg(rgb(th().text_primary)),
            ),
        ]));
    }

    if indicator_needed && content_height > 0 {
        let start = scroll + 1;
        let end = (scroll + shortcut_rows).min(shortcuts.len());
        let indicator = match (scroll > 0, scroll < max_scroll) {
            (true, true) => format!("  ↑↓ more  {start}-{end}/{}", shortcuts.len()),
            (true, false) => format!("  ↑ more  {start}-{end}/{}", shortcuts.len()),
            (false, true) => format!("  ↓ more  {start}-{end}/{}", shortcuts.len()),
            (false, false) => format!("  {start}-{end}/{}", shortcuts.len()),
        };
        lines.push(Line::styled(
            indicator,
            Style::default().fg(rgb(th().text_muted)),
        ));
    }

    let content = Paragraph::new(lines);
    frame.render_widget(content, inner);
}

fn render_unresolved_session_id(frame: &mut Frame, session_id: &str, area: Rect) {
    let muted = Style::default().fg(rgb(th().text_muted));
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::raw("  "),
            Span::styled("No session with ID ", muted),
            Span::styled(session_id, Style::default().fg(rgb(th().session_id))),
            Span::styled(" found", muted),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::raw("  "),
            Span::styled("To search transcripts for it as text, quote it: ", muted),
            Span::styled(
                format!("\"{session_id}\""),
                Style::default().fg(rgb(th().accent)),
            ),
        ]),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_list(frame: &mut Frame, app: &App, area: Rect) {
    if let Some(session_id) = app.unresolved_session_id() {
        render_unresolved_session_id(frame, session_id, area);
        return;
    }
    if app.is_session_lookup_loading() {
        let loading = Line::from(vec![
            Span::raw("  "),
            Span::styled(
                LOADING_SESSION_LABEL,
                Style::default().fg(rgb(th().text_muted)),
            ),
        ]);
        frame.render_widget(Paragraph::new(vec![Line::from(""), loading]), area);
        return;
    }

    let width = area.width as usize;
    let highlight_query = HighlightQuery::parse(app.shown_results_query());
    let frame_inputs = ListFrameInputs {
        width,
        query: &highlight_query,
        stop_query: StopQuery::parse(app.shown_results_query()),
        search_mode: app.list_search_mode(),
        source_label_column: app
            .has_multiple_sources()
            .then(crate::history::provider::list_label_column_width),
        now: app.clock().local_wall(),
    };

    let lines_per_item = list_lines_per_item(app.list_search_mode(), app.shown_results_query());
    let items_per_page = (area.height as usize) / lines_per_item;
    let offset = match (app.selected(), items_per_page) {
        (Some(sel), n) if n > 0 => (sel / n) * n,
        _ => 0,
    };
    let visible_count = items_per_page.max(1);
    let separator = "─".repeat(width);

    let visible_rows = app.filtered().iter().skip(offset).take(visible_count);
    let deleting_rows: Vec<usize> = visible_rows
        .clone()
        .enumerate()
        .filter(|&(_, &conv_idx)| app.is_deleting(&app.conversations()[conv_idx].path))
        .map(|(relative_idx, _)| relative_idx)
        .collect();
    let visible_items: Vec<ListItem> = visible_rows
        .enumerate()
        .map(|(relative_idx, &conv_idx)| {
            let conv = &app.conversations()[conv_idx];
            let row = build_list_row(
                conv,
                &frame_inputs,
                app.semantic_result_metadata(conv_idx),
                RowEvidence {
                    lexical: app.lexical_evidence(conv_idx),
                    line: app.list_line(conv_idx),
                    counts: app.selected_row_counts(conv_idx),
                },
            );
            let is_selected = app.selected() == Some(offset + relative_idx);
            style_list_row(
                row,
                &highlight_query,
                is_selected,
                &separator,
                lines_per_item,
            )
        })
        .collect();

    let list = List::new(visible_items);
    frame.render_widget(list, area);
    let lines_above_separator = lines_per_item as u16 - 1;
    for relative_idx in deleting_rows {
        let top = area.y + (relative_idx * lines_per_item) as u16;
        let row = Rect::new(area.x, top, area.width, lines_above_separator).intersection(area);
        dim_area(frame, row);
    }
}

/// Opens every line of a row. One string, so the width it is budgeted and
/// the cells it renders as cannot disagree.
const ROW_INDICATOR: &str = " ▌ ";

/// The inputs every row of one frame shares.
struct ListFrameInputs<'a> {
    width: usize,
    query: &'a HighlightQuery,
    /// The query's terms as the session's line matches them.
    stop_query: StopQuery,
    search_mode: ListSearchMode,
    /// The source label column's width when more than one source is listed;
    /// `None` leaves the project name unlabelled.
    source_label_column: Option<usize>,
    now: DateTime<Zone>,
}

/// What one row shows at its width, each part truncated to its budget,
/// before any style is applied.
struct ListRow {
    project: String,
    /// `None` when the title does not fit.
    custom_title_with_separator: Option<String>,
    /// `None` when the summary does not fit.
    summary_with_separator: Option<String>,
    /// Blank columns between the left parts and the right-aligned metadata.
    padding: usize,
    message_count: String,
    semantic_metadata: Option<String>,
    duration: Option<String>,
    timestamp: String,
    recency: Recency,
    /// The label slot in front of `preview`, padded to [`LINE_LABEL_WIDTH`]:
    /// the origin of the session's line, or the spinner's glyph or blank
    /// columns while the row waits for its line; `None` for a row without a
    /// line to show.
    line_label: Option<String>,
    preview: String,
    /// The selected row's counts of stops by origin, or the spinner's glyph
    /// while they are counted, after the preview and the blank columns
    /// ending the line at the row's width.
    counts: Option<(usize, String)>,
    /// The surroundings of a literal match the preview hides, on a line of
    /// its own.
    context: Option<String>,
}

/// A lexical search row's matches: the session's line once found, otherwise
/// its evidence; and the selected row's counts.
#[derive(Clone, Copy, Default)]
struct RowEvidence<'a> {
    lexical: Option<&'a LexicalEvidence>,
    line: Option<RowLine<'a>>,
    counts: Option<RowCounts<'a>>,
}

/// The blank columns between a row's origin label and its line.
const LINE_LABEL_GAP: usize = 2;

/// The columns of the label slot in front of a row's line: the longest
/// origin name, then [`LINE_LABEL_GAP`].
const LINE_LABEL_WIDTH: usize = longest_origin_name() + LINE_LABEL_GAP;

const fn longest_origin_name() -> usize {
    let mut longest = 0;
    let mut index = 0;
    while index < SearchOrigin::ALL.len() {
        let length = SearchOrigin::ALL[index].name().len();
        if length > longest {
            longest = length;
        }
        index += 1;
    }
    longest
}

/// The blank columns before the selected row's counts.
const COUNTS_GAP: usize = 2;

fn build_list_row(
    conv: &Conversation,
    frame_inputs: &ListFrameInputs,
    semantic_metadata: Option<&SemanticResultMetadata>,
    evidence: RowEvidence<'_>,
) -> ListRow {
    let width = frame_inputs.width;
    let semantic_mode = frame_inputs.search_mode == ListSearchMode::Semantic;

    let (timestamp, recency) = format_timestamp(conv.timestamp, frame_inputs.now);

    let message_count = if conv.message_count == 1 {
        "1 msg".to_string()
    } else {
        format!("{} msgs", conv.message_count)
    };

    let duration = conv
        .duration_minutes
        .map(|minutes| format_coarse_duration(minutes * 60));

    let semantic_metadata_part = (semantic_mode && width >= 70)
        .then(|| semantic_metadata.map(semantic_row_metadata))
        .flatten();
    let semantic_meta_len = semantic_metadata_part
        .as_ref()
        .map(|s| UnicodeWidthStr::width(s.as_str()) + 3)
        .unwrap_or(0);

    let duration_len = duration
        .as_ref()
        .map(|d| UnicodeWidthStr::width(d.as_str()) + 3)
        .unwrap_or(0);
    let right_len = UnicodeWidthStr::width(message_count.as_str())
        + duration_len
        + semantic_meta_len
        + 3
        + UnicodeWidthStr::width(timestamp.as_str());
    let indicator_len = UnicodeWidthStr::width(ROW_INDICATOR);
    let min_padding = 3;
    let left_budget = width.saturating_sub(indicator_len + right_len + min_padding);

    let raw_project_part = conv
        .project_name
        .as_ref()
        .map(|name| match frame_inputs.source_label_column {
            Some(column) => format!(
                "{:<width$} · {name}",
                conv.source.list_label(),
                width = column
            ),
            None => name.to_string(),
        })
        .unwrap_or_default();
    let has_title_or_summary = conv.custom_title.as_ref().is_some_and(|s| !s.is_empty())
        || conv.summary.as_ref().is_some_and(|s| !s.is_empty());
    let raw_project_width = UnicodeWidthStr::width(raw_project_part.as_str());
    let reserved_left_detail = if width < 90 && has_title_or_summary {
        (left_budget / 3).clamp(10, 24)
    } else {
        0
    };
    let project_budget = raw_project_width.min(left_budget.saturating_sub(reserved_left_detail));
    let project = simple_truncate(&raw_project_part, project_budget);
    let project_len = UnicodeWidthStr::width(project.as_str());

    let title_budget = left_budget.saturating_sub(project_len + 3);
    let custom_title_with_separator = conv
        .custom_title
        .as_ref()
        .filter(|s| !s.is_empty() && title_budget > 4)
        .map(|s| format!(" · {}", simple_truncate(s, title_budget)));
    let custom_title_len = custom_title_with_separator
        .as_ref()
        .map(|s| UnicodeWidthStr::width(s.as_str()))
        .unwrap_or(0);

    let available_for_summary = width.saturating_sub(
        indicator_len + project_len + custom_title_len + right_len + min_padding + 4,
    );
    let summary_with_separator = conv
        .summary
        .as_ref()
        .filter(|s| !s.is_empty() && available_for_summary > 5)
        .map(|s| {
            if UnicodeWidthStr::width(s.as_str()) > available_for_summary {
                format!(" · {}", simple_truncate(s, available_for_summary))
            } else {
                format!(" · {}", s)
            }
        });

    let left_len = indicator_len
        + project_len
        + custom_title_len
        + summary_with_separator
            .as_ref()
            .map(|s| UnicodeWidthStr::width(s.as_str()))
            .unwrap_or(0);
    let padding = width.saturating_sub(left_len + right_len + 1);

    let shown_line = evidence
        .line
        .filter(|_| !semantic_mode && !frame_inputs.query.context_text().is_empty());
    let label_slot = |label: &str| format!("{label:<LINE_LABEL_WIDTH$}");
    let (line_label, preview, counts, context) = match shown_line {
        Some(RowLine::Found(line)) => {
            let (preview, counts) =
                line_and_counts(line, &frame_inputs.stop_query, evidence.counts, width);
            (
                Some(label_slot(line.origin().name())),
                preview,
                counts,
                None,
            )
        }
        Some(RowLine::Awaited(glyph)) => {
            let (preview, context) = preview_and_context(
                conv,
                frame_inputs,
                semantic_metadata,
                evidence.lexical,
                LINE_LABEL_WIDTH,
            );
            let glyph = glyph.map(String::from).unwrap_or_default();
            (Some(label_slot(&glyph)), preview, None, context)
        }
        None => {
            let (preview, context) =
                preview_and_context(conv, frame_inputs, semantic_metadata, evidence.lexical, 0);
            (None, preview, None, context)
        }
    };

    ListRow {
        project,
        custom_title_with_separator,
        summary_with_separator,
        padding,
        message_count,
        semantic_metadata: semantic_metadata_part,
        duration,
        timestamp,
        recency,
        line_label,
        preview,
        counts,
        context,
    }
}

/// The session's line truncated around its terms to the row's `width`
/// after its origin label, and the counts, `counts` when given, at the
/// row's end with the blank columns before them. The line is truncated
/// first; counts that don't fit after a line of one column are left out.
fn line_and_counts(
    line: &ListLine,
    query: &StopQuery,
    counts: Option<RowCounts<'_>>,
    width: usize,
) -> (String, Option<(usize, String)>) {
    let line_budget = width.saturating_sub(4 + LINE_LABEL_WIDTH);
    let counts = counts
        .map(|counts| match counts {
            RowCounts::Counted(counts) => format_stop_counts(counts),
            RowCounts::Counting(glyph) => glyph.to_string(),
        })
        .filter(|counts| UnicodeWidthStr::width(counts.as_str()) + COUNTS_GAP < line_budget);
    let counts_width = counts.as_ref().map_or(0, |counts| {
        UnicodeWidthStr::width(counts.as_str()) + COUNTS_GAP
    });
    let text = line.text();
    let ranges = query
        .finder()
        .term_ranges(text)
        .into_iter()
        .map(|range| (range.start, range.end))
        .collect();
    let preview = truncate_around_ranges(text, ranges, line_budget - counts_width);
    let counts = counts.map(|counts| {
        let padding = line_budget
            .saturating_sub(UnicodeWidthStr::width(counts.as_str()))
            .saturating_sub(UnicodeWidthStr::width(preview.as_str()));
        (padding, counts)
    });
    (preview, counts)
}

/// Each origin's count of stops, in precedence order, a count of zero left
/// out: `wrote 1 · said 2`.
fn format_stop_counts(counts: &OriginStopCounts) -> String {
    SearchOrigin::ALL
        .iter()
        .zip(counts)
        .filter(|(_, count)| **count > 0)
        .map(|(origin, count)| format!("{} {count}", origin.name()))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The preview line and, when a literal match hides outside it, the context
/// line, each truncated to the row's width: the preview after a label slot
/// `label_width` columns wide.
fn preview_and_context(
    conv: &Conversation,
    frame_inputs: &ListFrameInputs,
    semantic_metadata: Option<&SemanticResultMetadata>,
    lexical_evidence: Option<&LexicalEvidence>,
    label_width: usize,
) -> (String, Option<String>) {
    let width = frame_inputs.width;
    let semantic_mode = frame_inputs.search_mode == ListSearchMode::Semantic;
    let query_normalized = frame_inputs.query.context_text();

    let max_preview_len = width.saturating_sub(4 + label_width);
    let shown_evidence = lexical_evidence.filter(|_| !semantic_mode || semantic_metadata.is_none());
    let lexical_context = shown_evidence.and_then(|evidence| {
        build_context_segments_from_ranges(
            &evidence.texts(conv),
            &evidence.context_ranges,
            max_preview_len,
        )
    });
    let semantic_preview = semantic_metadata
        .filter(|_| semantic_mode && !query_normalized.is_empty())
        .map(|metadata| sanitize_preview(&metadata.explanation.evidence_preview));
    let preview_text = if let Some(preview) = semantic_preview {
        preview
    } else if let Some(context) = lexical_context.as_ref() {
        context.clone()
    } else {
        sanitize_preview(
            shown_evidence.map_or(conv.preview.as_str(), |evidence| evidence.preview(conv)),
        )
    };
    let preview = if query_normalized.is_empty() {
        simple_truncate(&preview_text, max_preview_len)
    } else if semantic_mode && frame_inputs.query.has_match(&preview_text) {
        build_match_segments_for_query(&preview_text, frame_inputs.query, max_preview_len)
    } else if semantic_mode || lexical_context.is_some() {
        simple_truncate(&preview_text, max_preview_len)
    } else {
        build_match_segments(&preview_text, &query_normalized, max_preview_len)
    };

    let context = if lexical_context.is_none() && frame_inputs.query.needs_literal_context(&preview)
    {
        literal_context_line(
            conv,
            lexical_evidence,
            &preview,
            frame_inputs.query,
            width.saturating_sub(4),
        )
    } else {
        None
    };

    (preview, context)
}

/// The context line of the literals of `query` that `preview` doesn't
/// contain. Under a window, when `evidence` was built from texts in memory,
/// the line comes from the hits it found in the texts of the messages inside
/// the window; otherwise from `conv`'s title, summary and dialogue.
fn literal_context_line(
    conv: &Conversation,
    evidence: Option<&LexicalEvidence>,
    preview: &str,
    query: &HighlightQuery,
    max_width: usize,
) -> Option<String> {
    match evidence.and_then(LexicalEvidence::literal_hits_under_window) {
        Some((texts, found)) => {
            build_literal_context_segments_from_hits(&texts, found, preview, query, max_width)
        }
        None => {
            build_literal_context_segments(&literal_context_texts(conv), preview, query, max_width)
        }
    }
}

/// The row's `lines_per_item` lines, with the theme's styles applied and the
/// query's matches highlighted.
fn style_list_row<'a>(
    row: ListRow,
    query: &HighlightQuery,
    is_selected: bool,
    separator: &'a str,
    lines_per_item: usize,
) -> ListItem<'a> {
    let indicator_style = if is_selected {
        Style::default().fg(rgb(th().accent))
    } else {
        Style::default().fg(rgb(th().border))
    };
    let project_style = if is_selected {
        Style::default().fg(rgb(th().text_primary)).bold()
    } else {
        Style::default().fg(rgb(th().text_primary))
    };
    let summary_style = Style::default().fg(rgb(th().summary));
    let summary_highlight_style = Style::default().fg(rgb(th().summary_highlight));
    let highlight_style = if is_selected {
        Style::default().fg(rgb(th().accent)).bold()
    } else {
        Style::default().fg(rgb(th().accent))
    };
    let selection_bg = if is_selected {
        Style::default().bg(rgb(th().selection_bg))
    } else {
        Style::default()
    };
    let custom_title_style = Style::default().fg(rgb(th().custom_title));
    let custom_title_highlight_style = Style::default().fg(rgb(th().custom_title_highlight));
    let dot_separator_style = Style::default().fg(rgb(th().dot_separator));

    let mut header_spans = vec![Span::styled(ROW_INDICATOR, indicator_style)];
    header_spans.extend(highlight(
        query,
        &row.project,
        project_style,
        highlight_style,
    ));
    if let Some(ref title) = row.custom_title_with_separator {
        header_spans.extend(highlight(
            query,
            title,
            custom_title_style,
            custom_title_highlight_style,
        ));
    }
    if let Some(ref summary) = row.summary_with_separator {
        header_spans.extend(highlight(
            query,
            summary,
            summary_style,
            summary_highlight_style,
        ));
    }
    header_spans.push(Span::raw(" ".repeat(row.padding)));
    header_spans.push(Span::styled(
        row.message_count,
        Style::default().fg(rgb(th().msg_count)),
    ));
    if let Some(metadata_text) = row.semantic_metadata {
        header_spans.push(Span::styled(" · ", dot_separator_style));
        header_spans.push(Span::styled(
            metadata_text,
            Style::default().fg(rgb(th().accent)),
        ));
    }
    if let Some(duration) = row.duration {
        header_spans.push(Span::styled(" · ", dot_separator_style));
        header_spans.push(Span::styled(
            duration,
            Style::default().fg(rgb(th().duration_color)),
        ));
    }
    header_spans.push(Span::styled(" · ", dot_separator_style));
    let timestamp_color = match row.recency {
        Recency::Now => th().timestamp_now,
        Recency::Minutes => th().timestamp_minutes,
        Recency::Hours => th().timestamp_hours,
        Recency::Days => th().timestamp_days,
        Recency::Old => th().text_secondary,
    };
    header_spans.push(Span::styled(
        row.timestamp,
        Style::default().fg(rgb(timestamp_color)),
    ));
    let header = Line::from(header_spans).style(selection_bg);

    let mut preview_spans = vec![Span::styled(ROW_INDICATOR, indicator_style)];
    if let Some(label) = row.line_label {
        preview_spans.push(Span::styled(label, Style::default().fg(rgb(th().accent))));
    }
    preview_spans.extend(highlight(
        query,
        &row.preview,
        Style::default().fg(rgb(th().preview)),
        highlight_style,
    ));
    if let Some((padding, counts)) = row.counts {
        preview_spans.push(Span::raw(" ".repeat(padding)));
        preview_spans.push(Span::styled(
            counts,
            Style::default().fg(rgb(th().text_muted)),
        ));
    }
    let preview = Line::from(preview_spans).style(selection_bg);

    let context_line = row.context.map(|context_text| {
        let mut context_spans = vec![Span::styled(ROW_INDICATOR, indicator_style)];
        context_spans.extend(highlight(
            query,
            &context_text,
            Style::default().fg(rgb(th().context_base)),
            Style::default().fg(rgb(th().context_highlight)),
        ));
        Line::from(context_spans).style(selection_bg)
    });

    let separator = Line::from(Span::styled(
        separator,
        Style::default().fg(rgb(th().separator)),
    ));

    let mut lines = vec![header, preview];
    lines.extend(context_line);
    let indicator_line =
        Line::from(Span::styled(ROW_INDICATOR, indicator_style)).style(selection_bg);
    fill_to_lines_per_item(&mut lines, indicator_line, lines_per_item);
    lines.push(separator);
    ListItem::new(lines)
}

/// Adds `filler` until `lines` and the row's separator after them are
/// `lines_per_item` tall, the height the list pages and maps clicks by.
fn fill_to_lines_per_item<'a>(lines: &mut Vec<Line<'a>>, filler: Line<'a>, lines_per_item: usize) {
    while lines.len() + 1 < lines_per_item {
        lines.push(filler.clone());
    }
}

/// Recency level for timestamp color grading
enum Recency {
    Now,
    Minutes,
    Hours,
    Days,
    Old,
}

/// Format a timestamp as relative time for recent entries, absolute for older ones,
/// in `now`'s zone. Returns (formatted_string, recency) for colour grading.
fn format_timestamp(timestamp: DateTime<Local>, now: DateTime<Zone>) -> (String, Recency) {
    let timestamp = timestamp.with_timezone(&now.timezone());
    let age = now.signed_duration_since(timestamp);

    // Future timestamps (clock skew): show absolute
    if age.num_seconds() < 0 {
        return (timestamp.format("%b %d, %H:%M").to_string(), Recency::Old);
    }

    let seconds = age.num_seconds();
    let minutes = age.num_minutes();
    let hours = age.num_hours();

    if seconds < 60 {
        return ("just now".to_string(), Recency::Now);
    }
    if minutes < 60 {
        return (format!("{minutes} min ago"), Recency::Minutes);
    }
    if hours < 24 {
        return (
            format!("{hours} hour{} ago", if hours == 1 { "" } else { "s" }),
            Recency::Hours,
        );
    }

    // Use calendar day difference for "yesterday" accuracy
    let day_diff = now
        .date_naive()
        .signed_duration_since(timestamp.date_naive())
        .num_days();
    if day_diff == 1 {
        return ("yesterday".to_string(), Recency::Days);
    }
    if day_diff < 7 {
        return (format!("{day_diff} days ago"), Recency::Days);
    }

    (timestamp.format("%b %d, %H:%M").to_string(), Recency::Old)
}

/// The text with the query's matches in `highlight_style` and the rest in
/// `base_style`.
fn highlight(
    query: &HighlightQuery,
    text: &str,
    base_style: Style,
    highlight_style: Style,
) -> Vec<Span<'static>> {
    highlight_ranges(text, query.match_ranges(text), base_style, highlight_style)
}

#[cfg(test)]
fn highlight_text(
    text: &str,
    query: &str,
    base_style: Style,
    highlight_style: Style,
) -> Vec<Span<'static>> {
    highlight_ranges(
        text,
        find_normalized_match_ranges(text, query),
        base_style,
        highlight_style,
    )
}

fn highlight_ranges(
    text: &str,
    ranges: Vec<(usize, usize)>,
    base_style: Style,
    highlight_style: Style,
) -> Vec<Span<'static>> {
    if ranges.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }

    let merged = merge_match_ranges(ranges)
        .into_iter()
        .filter(|(_, end)| *end <= text.len())
        .collect::<Vec<_>>();

    if merged.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }

    let mut spans = Vec::new();
    let mut pos = 0;

    for (start, end) in &merged {
        if *start > pos {
            spans.push(Span::styled(text[pos..*start].to_string(), base_style));
        }
        spans.push(Span::styled(
            text[*start..*end].to_string(),
            highlight_style,
        ));
        pos = *end;
    }

    if pos < text.len() {
        spans.push(Span::styled(text[pos..].to_string(), base_style));
    }

    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{Clock, TestClock};
    use crate::history::OtherRearview;
    use crate::history::environment::test_support::{
        cache_session, environment_on, test_environment,
    };
    use crate::history::{AwaitedRefresh, Conversation, Source};
    use crate::search::query::ParsedQuery;
    use crate::semantic::types::{
        SemanticChunkIdentity, SemanticExplanation, SemanticQuality, SemanticRationaleKind,
        SemanticScoreBreakdown,
    };
    use crate::tui::actions_menu::MenuAvailability;
    use crate::tui::app::claude_home::{ClaudeHome, viewer_over};
    use crate::tui::app::{
        ANOTHER_REBUILD_LABEL, ANOTHER_REFRESH_LABEL, Action, CountHighlight, DirectFile,
        ListFilters, SemanticProgress, SemanticResultKind, SemanticResultMetadata,
        TuiSearchOptions, ViewStops,
    };
    use crate::tui::semantic_worker::{SemanticSearchMessage, SemanticSearchResponse};
    use crate::tui::viewer::ToolDisplayMode;
    use chrono::TimeZone;
    use crossterm::event::{KeyCode, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::{Backend, TestBackend};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, mpsc};

    #[test]
    fn view_help_overlay_handles_tiny_terminal() {
        for (width, height) in [(20, 8), (10, 3), (2, 2), (1, 1)] {
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    render_help_overlay(
                        frame,
                        true,
                        false,
                        false,
                        false,
                        &KeyBindings::default(),
                        0,
                    )
                })
                .unwrap();
        }
    }

    #[test]
    fn list_help_overlay_handles_tiny_terminal() {
        for (width, height) in [(20, 8), (10, 3), (2, 2), (1, 1)] {
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    render_help_overlay(
                        frame,
                        false,
                        false,
                        false,
                        false,
                        &KeyBindings::default(),
                        0,
                    )
                })
                .unwrap();
        }
    }

    #[test]
    fn gutter_marks_focused_call_its_gap_and_run_around_it() {
        use crate::tui::app::AppMode;
        use crossterm::event::{KeyCode, KeyModifiers};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"run it"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"one\ntwo\nthree\nfour\nfive"}},{"type":"tool_use","id":"toolu_2","name":"Read","input":{"file_path":"src/lib.rs"}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut app = viewer_on_cached_session(&path, 80);
        app.handle_key(KeyCode::Char('J'), KeyModifiers::empty(), 17);
        app.handle_key(KeyCode::Right, KeyModifiers::empty(), 17);
        crate::tui::app::test_waits::finish_view_render(&mut app, 17);
        let AppMode::View(state) = app.app_mode() else {
            unreachable!()
        };
        assert_eq!(state.focused_call(), Some(0));

        let backend = TestBackend::new(80, 17);
        let mut terminal = Terminal::new(backend).unwrap();
        let now = app.clock().now();
        terminal
            .draw(|frame| render_view_content(frame, state, frame.area(), now))
            .unwrap();

        let run = &state.message_ranges[1];
        let [bash, read] = state.call_ranges.as_slice() else {
            panic!("two calls expected, got {}", state.call_ranges.len());
        };
        // The run's rows: its heading, the Bash input, the Read's rows with a
        // blank on either side, the Bash result.
        let bash_result = bash.result.as_ref().unwrap();
        assert!(!bash.contains_line(run.start_line));
        assert!(bash.input.end_line < read.input.start_line);
        assert!(read.input.end_line < bash_result.start_line);
        assert_eq!(bash_result.end_line, run.end_line);

        let accent = rgb(th().accent);
        for line in run.start_line..run.end_line {
            let expected = if line == run.start_line {
                ('▏', rgb(th().text_muted))
            } else if bash.contains_line(line) {
                ('▌', accent)
            } else {
                ('▏', accent)
            };
            let row = row_text(&terminal, line as u16);
            let mark = (
                row.chars().next().unwrap(),
                cell_fg(&terminal, 0, line as u16),
            );
            assert_eq!(mark, expected, "line {line}: {row:?}");
            assert_eq!(
                content_background(&terminal, line as u16),
                background_of_mark(mark.0),
                "line {line}: the rows `▌` marks have the focus background"
            );
        }
    }

    #[test]
    fn gutter_marks_focused_invocation_or_result_alone() {
        use crate::tui::viewer::CallPart;
        use crossterm::event::{KeyCode, KeyModifiers};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"run it"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"one\ntwo"}},{"type":"tool_use","id":"toolu_2","name":"Read","input":{"file_path":"src/lib.rs"}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok\ndone"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut app = viewer_on_cached_session(&path, 80);
        for code in [KeyCode::Char('J'), KeyCode::Right] {
            app.handle_key(code, KeyModifiers::empty(), 17);
            crate::tui::app::test_waits::finish_view_render(&mut app, 17);
        }
        // The run's rows: its heading, the Bash call's two rows, the Read's
        // row with a blank on either side, the Bash result's two rows.
        let marks_of_run = |app: &App| {
            let state = view_state(app);
            let mut terminal = Terminal::new(TestBackend::new(80, 17)).unwrap();
            terminal
                .draw(|frame| render_view_content(frame, state, frame.area(), app.clock().now()))
                .unwrap();
            let rows = state.message_ranges[1].rows();
            assert_eq!(rows.len(), 8, "the run's rows: {rows:?}");
            rows.map(|line| {
                let row = row_text(&terminal, line as u16);
                let mark = row.chars().next().unwrap();
                assert_eq!(
                    content_background(&terminal, line as u16),
                    background_of_mark(mark),
                    "line {line}: the rows with the `▌` mark have the focus background"
                );
                let expected_color = match mark {
                    '▌' => th().accent,
                    _ => th().text_muted,
                };
                assert_eq!(
                    cell_fg(&terminal, 0, line as u16),
                    rgb(expected_color),
                    "line {line}: the `▌` mark is the accent colour, the `▏` mark muted"
                );
                mark
            })
            .collect::<String>()
        };

        app.handle_key(KeyCode::Right, KeyModifiers::empty(), 17);
        assert_eq!(
            view_state(&app).focused_call_part().map(|(part, _)| part),
            Some(CallPart::Invocation)
        );
        assert_eq!(
            marks_of_run(&app),
            "▏▌▌▏▏▏▏▏",
            "the invocation's rows are marked, the rest of the run dimly"
        );

        app.handle_key(KeyCode::Char('J'), KeyModifiers::empty(), 17);
        assert_eq!(
            marks_of_run(&app),
            "▏▏▏▏▏▏▌▌",
            "the result's rows are marked, the rest of the run and the gap dimly"
        );
    }

    /// The background of row `y`'s content area, its first and last cells
    /// alike, and of no cell before it.
    fn content_background(terminal: &Terminal<TestBackend>, y: u16) -> Color {
        let buffer = terminal.backend().buffer();
        let column = viewer::content_area_column(false) as u16;
        let last = buffer.area.width - 1;
        assert_eq!(
            buffer[(column, y)].bg,
            buffer[(last, y)].bg,
            "row {y}: one background across the content area"
        );
        assert!(
            (0..column).all(|x| buffer[(x, y)].bg == Color::Reset),
            "row {y}: the gutter and ledger columns keep the pane's background"
        );
        buffer[(column, y)].bg
    }

    fn background_of_mark(mark: char) -> Color {
        if mark == '▌' {
            rgb(th().focus_bg)
        } else {
            Color::Reset
        }
    }

    #[test]
    fn gutter_and_background_mark_focused_block_and_item() {
        use crate::tui::app::{Focus, TextBlockFocus};
        use crossterm::event::{KeyCode, KeyModifiers};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocks.jsonl");
        let reply = "First paragraph.\n\n- one\n- two\n\nLast paragraph.";
        let lines = [
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "intro"}}),
            serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}}),
        ];
        std::fs::write(&path, lines.map(|line| line.to_string() + "\n").concat()).unwrap();
        let mut app = viewer_on_cached_session(&path, 80);
        for code in [KeyCode::Char('J'), KeyCode::Right, KeyCode::Char('J')] {
            app.handle_key(code, KeyModifiers::empty(), 17);
        }
        let draw = |app: &App| {
            let mut terminal = Terminal::new(TestBackend::new(80, 17)).unwrap();
            terminal
                .draw(|frame| {
                    render_view_content(frame, view_state(app), frame.area(), app.clock().now())
                })
                .unwrap();
            terminal
        };
        let marks_of = |terminal: &Terminal<TestBackend>, app: &App| {
            let message = view_state(app).message_ranges[1].rows();
            message
                .map(|line| {
                    let mark = row_text(terminal, line as u16).chars().next().unwrap();
                    assert_eq!(
                        content_background(terminal, line as u16),
                        background_of_mark(mark),
                        "line {line}: the rows `▌` marks have the focus background"
                    );
                    mark
                })
                .collect::<String>()
        };

        assert_eq!(
            view_state(&app).focus,
            Some(Focus {
                text_block: Some(TextBlockFocus {
                    block: 1,
                    item: None
                }),
                ..Focus::message(1)
            })
        );
        assert_eq!(
            marks_of(&draw(&app), &app),
            "▏▏▌▌▏▏",
            "the list's rows are marked, the paragraphs and blank rows dimly"
        );

        app.handle_key(KeyCode::Right, KeyModifiers::empty(), 17);
        assert_eq!(
            marks_of(&draw(&app), &app),
            "▏▏▌▏▏▏",
            "the first item is marked"
        );
        app.handle_key(KeyCode::Char('J'), KeyModifiers::empty(), 17);
        assert_eq!(
            marks_of(&draw(&app), &app),
            "▏▏▏▌▏▏",
            "the second item is marked"
        );

        app.handle_key(KeyCode::Left, KeyModifiers::empty(), 17);
        assert_eq!(
            marks_of(&draw(&app), &app),
            "▏▏▌▌▏▏",
            "the list is marked again"
        );
        app.handle_key(KeyCode::Left, KeyModifiers::empty(), 17);
        assert_eq!(
            marks_of(&draw(&app), &app),
            "▌▌▌▌▌▌",
            "the whole message, its blank rows included, is marked"
        );
    }

    #[test]
    fn focus_background_leaves_ledger_and_cells_with_background_of_their_own() {
        let focus = Color::Rgb(1, 2, 3);
        let found = Style::default().bg(Color::Yellow);
        let spans = vec![
            Span::raw("▌ "),
            Span::raw("   Claude"),
            Span::raw(" │ "),
            Span::styled("match", found),
            Span::raw(" after"),
        ];

        let tinted = with_background_from(spans, 13, 30, focus);

        let cells: Vec<(String, Option<Color>)> = tinted
            .iter()
            .map(|span| (span.content.to_string(), span.style.bg))
            .collect();
        assert_eq!(
            cells,
            [
                ("▌ ".to_owned(), None),
                ("   Claude".to_owned(), None),
                (" │".to_owned(), None),
                (" ".to_owned(), Some(focus)),
                ("match".to_owned(), Some(Color::Yellow)),
                (" after".to_owned(), Some(focus)),
                (" ".repeat(5), Some(focus)),
            ]
        );
    }

    /// A timestamp in the test clock's year, so its date doesn't show a year.
    fn this_year(rest: &str) -> String {
        use chrono::Datelike;
        format!("{}-{rest}", TestClock::start_wall().year())
    }

    fn local_day(timestamp: &str) -> chrono::NaiveDate {
        DateTime::parse_from_rfc3339(timestamp)
            .unwrap()
            .with_timezone(&Local)
            .date_naive()
    }

    /// The viewer, `frame_width` columns wide, open on the Claude Code
    /// session at `path`, which a load cached first.
    fn viewer_on_cached_session(path: &Path, frame_width: usize) -> App {
        let row = cache_session(Source::Claude, path, &[]);
        let mut app = App::new_with_options(
            vec![row],
            ToolDisplayMode::Hidden,
            false,
            KeyBindings::default(),
            vec![],
            TuiSearchOptions::default(),
            test_environment(Vec::new(), None),
        );
        app.enter_view_mode(frame_width);
        app
    }

    /// The viewer open on a session with ten lines from the user at `asked`,
    /// then ten from Claude at `answered`.
    fn session_view(dir: &tempfile::TempDir, asked: &str, answered: &str) -> App {
        let body = (1..=10)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\\n");
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            format!(
                "{{\"type\":\"user\",\"timestamp\":\"{asked}\",\"message\":{{\"role\":\"user\",\"content\":\"{body}\"}}}}\n\
                 {{\"type\":\"assistant\",\"timestamp\":\"{answered}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{body}\"}}]}}}}\n"
            ),
        )
        .unwrap();
        viewer_on_cached_session(&path, 80)
    }

    fn view_state(app: &App) -> &ViewState {
        let crate::tui::app::AppMode::View(state) = app.app_mode() else {
            panic!("the app is in the viewer");
        };
        state
    }

    #[test]
    fn view_header_shows_multi_day_sessions_date_range() {
        let dir = tempfile::tempdir().unwrap();
        let (asked, answered) = (this_year("09-26T12:00:00Z"), this_year("09-28T12:00:00Z"));
        let app = session_view(&dir, &asked, &answered);

        let today = app.today();
        let expected = format!(
            "{} – {}",
            short_date(local_day(&asked), today),
            short_date(local_day(&answered), today)
        );
        let conversation = &app.conversations()[0];
        assert_eq!(
            header_dates(
                &HeaderRow::of(conversation),
                view_state(&app),
                today,
                Zone::System
            ),
            expected
        );
    }

    #[test]
    fn view_header_shows_one_day_sessions_date_and_time() {
        let dir = tempfile::tempdir().unwrap();
        let (asked, answered) = (this_year("09-26T12:00:00Z"), this_year("09-26T12:01:00Z"));
        let app = session_view(&dir, &asked, &answered);

        let last = DateTime::parse_from_rfc3339(&answered)
            .unwrap()
            .with_timezone(&Local);
        let expected = format!(
            "{} {}",
            short_date(last.date_naive(), app.today()),
            last.format("%H:%M")
        );
        let conversation = &app.conversations()[0];
        assert_eq!(
            header_dates(
                &HeaderRow::of(conversation),
                view_state(&app),
                app.today(),
                Zone::System
            ),
            expected
        );
    }

    #[test]
    fn status_bar_names_top_rows_day_while_timing_is_shown() {
        use crossterm::event::{KeyCode, KeyModifiers};

        let dir = tempfile::tempdir().unwrap();
        let (asked, answered) = (this_year("09-26T12:00:00Z"), this_year("09-28T12:00:00Z"));
        let mut app = session_view(&dir, &asked, &answered);
        let today = app.today();
        let first_day = short_date(local_day(&asked), today);
        let last_day = short_date(local_day(&answered), today);

        let untimed = scroll_position(view_state(&app), today, Zone::System).to_string();
        assert!(!untimed.contains(&first_day), "{untimed}");

        app.handle_key(KeyCode::Char('i'), KeyModifiers::empty(), 4);
        crate::tui::app::test_waits::finish_view_render(&mut app, 4);
        let top = scroll_position(view_state(&app), today, Zone::System).to_string();
        assert!(top.contains(&format!(" {first_day}]")), "{top}");

        app.handle_key(KeyCode::Char('G'), KeyModifiers::empty(), 4);
        let bottom = scroll_position(view_state(&app), today, Zone::System).to_string();
        assert!(bottom.contains(&format!(" {last_day}]")), "{bottom}");
    }

    #[test]
    fn stop_across_two_rows_colours_its_terms_on_each() {
        use crate::search::lexical::stops::StopQuery;
        use crate::tui::app::AppMode;
        use crossterm::event::{KeyCode, KeyModifiers};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wrapped.jsonl");
        let message = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": format!("{} cache rebuild", "word ".repeat(30))}
        });
        std::fs::write(&path, format!("{message}\n")).unwrap();
        let mut app = viewer_on_cached_session(&path, 80);
        for key in "/cache rebuild"
            .chars()
            .map(KeyCode::Char)
            .chain([KeyCode::Enter])
        {
            app.handle_key(key, KeyModifiers::empty(), 17);
        }
        let query = StopQuery::parse("cache rebuild");
        let terms = |state: &ViewState| {
            viewer::term_highlights(
                &state.rendered_lines,
                0..state.rendered_lines.len(),
                viewer::row_content_column(state.show_timing),
                &query.finder(),
            )
        };
        let frame_width = (40..=100)
            .find(|&width| {
                app.check_view_resize(width);
                crate::tui::app::test_waits::finish_view_render(&mut app, 17);
                crate::tui::app::test_waits::finish_view_search(&mut app);
                let AppMode::View(state) = app.app_mode() else {
                    unreachable!()
                };
                let found = terms(state);
                found.len() == 2 && found[0].row != found[1].row
            })
            .expect("a width that puts the two words on two rows");
        let AppMode::View(state) = app.app_mode() else {
            unreachable!()
        };

        let mut terminal = Terminal::new(TestBackend::new(frame_width as u16, 17)).unwrap();
        let now = app.clock().now();
        terminal
            .draw(|frame| render_view_content(frame, state, frame.area(), now))
            .unwrap();

        for (range, word) in terms(state).iter().zip(["cache", "rebuild"]) {
            let y = (range.row - state.scroll_offset) as u16;
            let row = row_text(&terminal, y);
            let start = row[..row.find(word).unwrap()].chars().count() as u16;
            let highlighted: Vec<Color> = (start..start + word.len() as u16)
                .map(|x| terminal.backend().buffer()[(x, y)].bg)
                .collect();
            assert_eq!(highlighted, vec![Color::Yellow; word.len()], "{row:?}");
        }
    }

    fn terminal_contents(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn row_text(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    fn cell_fg(terminal: &Terminal<TestBackend>, x: u16, y: u16) -> Color {
        terminal.backend().buffer()[(x, y)].fg
    }

    /// The column where `text` starts on row `y`; the row must be ASCII up to
    /// that point for the byte offset to be the column.
    fn column_of(terminal: &Terminal<TestBackend>, y: u16, text: &str) -> u16 {
        let row = row_text(terminal, y);
        let offset = row
            .find(text)
            .unwrap_or_else(|| panic!("no {text:?} in row {y}: {row:?}"));
        assert!(row[..offset].is_ascii(), "{row:?}");
        offset as u16
    }

    fn assert_cursor_inside(terminal: &mut Terminal<TestBackend>, width: u16) {
        let cursor = terminal.backend_mut().get_cursor_position().unwrap();
        assert_eq!(cursor.y, 0);
        assert!(cursor.x < width, "cursor {cursor:?} outside width {width}");
    }

    fn test_conversation() -> Conversation {
        Conversation {
            source: crate::history::Source::Claude,
            subagents: Vec::new(),
            session_id: "session".to_owned(),
            path: PathBuf::from("/tmp/session.jsonl"),
            index: 0,
            timestamp: Local.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
            preview: "lexical preview sentinel".to_string(),
            preview_first: "lexical preview sentinel".to_string(),
            preview_last: "lexical preview sentinel".to_string(),
            full_text: "tool output sentinel summary sentinel cwd sentinel".to_string(),
            agent_search_text: String::new(),
            thinking_and_tool_call_text: String::new(),
            semantic_turns: vec!["semantic visible text".to_string()],
            semantic_turn_ranges: vec![crate::agent::refs::MessageRange::single(1)],
            search_text_lower: "lexical preview sentinel".to_string(),
            project_name: Some("project sentinel".to_string()),
            project_path: None,
            cwd: Some(PathBuf::from("/cwd/sentinel")),
            message_count: 1,
            message_times: crate::history::MessageTimes::default(),
            message_text_starts: crate::history::MessageTextStarts::default(),
            assistant_messages: 1,
            parse_errors: Vec::new(),
            summary: Some("summary sentinel".to_string()),
            custom_title: Some("title sentinel".to_string()),
            external_title: None,
            model: None,
            total_tokens: 0,
            duration_minutes: None,
            fingerprint: None,
            has_transient_read_error: false,
            is_missing_earlier_turns: false,
            cached_session: None,
            cache_address: None,
            publication: crate::history::sqlite_cache::Publication::Unpublished {
                discovered: Vec::new(),
            },
        }
    }

    /// A month past the test conversation, so a row dates it absolutely as
    /// `Jan 01, 00:00`.
    fn a_month_later() -> DateTime<Zone> {
        Zone::System.with_ymd_and_hms(2024, 2, 1, 0, 0, 0).unwrap()
    }

    fn lexical_row(conversation: &Conversation, width: usize) -> ListRow {
        let query = HighlightQuery::parse("");
        let frame_inputs = ListFrameInputs {
            width,
            query: &query,
            stop_query: StopQuery::parse(""),
            search_mode: ListSearchMode::Lexical,
            source_label_column: None,
            now: a_month_later(),
        };
        build_list_row(conversation, &frame_inputs, None, RowEvidence::default())
    }

    fn semantic_row(width: usize, query: &str, metadata: &SemanticResultMetadata) -> ListRow {
        let stop_query = StopQuery::parse(query);
        let query = HighlightQuery::parse(query);
        let frame_inputs = ListFrameInputs {
            width,
            query: &query,
            stop_query,
            search_mode: ListSearchMode::Semantic,
            source_label_column: None,
            now: a_month_later(),
        };
        build_list_row(
            &test_conversation(),
            &frame_inputs,
            Some(metadata),
            RowEvidence::default(),
        )
    }

    /// The columns the header fills: the indicator, the left parts, the
    /// padding and the right-aligned metadata. The row's last column stays
    /// blank, so a header fills its width less one.
    fn header_width(row: &ListRow) -> usize {
        let width = |text: &str| UnicodeWidthStr::width(text);
        let part = |text: &Option<String>| text.as_deref().map(width).unwrap_or(0);
        let separated_part =
            |text: &Option<String>| text.as_deref().map(|s| width(s) + 3).unwrap_or(0);
        width(ROW_INDICATOR)
            + width(&row.project)
            + part(&row.custom_title_with_separator)
            + part(&row.summary_with_separator)
            + row.padding
            + width(&row.message_count)
            + separated_part(&row.semantic_metadata)
            + separated_part(&row.duration)
            + 3
            + width(&row.timestamp)
    }

    fn semantic_app() -> App {
        semantic_app_on(Arc::new(TestClock::default()))
    }

    fn semantic_app_on(clock: Arc<TestClock>) -> App {
        App::new_with_options(
            vec![test_conversation()],
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            vec![],
            TuiSearchOptions {
                default_mode: ListSearchMode::Semantic,
            },
            environment_on(clock),
        )
    }

    /// A lexical list of `rows` with tools truncated, on `clock`.
    fn lexical_app_on(rows: Vec<Conversation>, clock: Arc<TestClock>) -> App {
        App::new_with_options(
            rows,
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            vec![],
            TuiSearchOptions::default(),
            environment_on(clock),
        )
    }

    fn semantic_searching_app(query: &str, progress: SemanticProgress) -> App {
        semantic_searching_app_on(query, progress, Arc::new(TestClock::default()))
    }

    fn semantic_searching_app_on(
        query: &str,
        progress: SemanticProgress,
        clock: Arc<TestClock>,
    ) -> App {
        let mut app = semantic_app_on(clock);
        let (response_tx, response_rx) = mpsc::channel();
        app.set_query_for_test(query);
        app.set_semantic_receiver_for_test(7, response_rx);
        app.set_semantic_prewarm_generation_for_test(7);
        response_tx
            .send(SemanticSearchMessage::Progress {
                generation: 7,
                progress,
            })
            .unwrap();
        app.receive_search_results();
        app
    }

    fn test_semantic_metadata(evidence_preview: &str) -> SemanticResultMetadata {
        test_semantic_metadata_with_scores(
            evidence_preview,
            SemanticScoreBreakdown::new(1.0, 0.0),
            SemanticRationaleKind::SemanticOnly,
        )
    }

    fn test_semantic_metadata_with_scores(
        evidence_preview: &str,
        score_breakdown: SemanticScoreBreakdown,
        rationale_kind: SemanticRationaleKind,
    ) -> SemanticResultMetadata {
        SemanticResultMetadata {
            kind: SemanticResultKind::Embedded,
            score_breakdown,
            explanation: SemanticExplanation {
                quality: SemanticQuality::Strong,
                quality_label: "strong",
                matched_terms: Vec::new(),
                evidence_preview: evidence_preview.to_string(),
                rationale_kind,
                chunk: SemanticChunkIdentity {
                    conversation_index: 0,
                    session: "test-session".to_string(),
                    chunk_index: 0,
                    message_range: crate::agent::refs::MessageRange::single(1),
                },
            },
        }
    }

    fn app_with_active_filters(filters: &[(&str, &str)]) -> App {
        let mut app = semantic_searching_app("query", SemanticProgress::Complete);
        app.set_active_filters(
            filters
                .iter()
                .map(|(label, value)| crate::history::FilterTerm::new(*label, *value))
                .collect(),
        );
        app
    }

    /// The filters themselves are too wide to sit beside the count, so the bar
    /// carries the cue to the key that lists them.
    #[test]
    fn search_bar_points_at_key_that_lists_active_filters() {
        let app = app_with_active_filters(&[("since", "2026-08-17 13:45")]);
        let backend = TestBackend::new(90, 4);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_search_bar(frame, &app, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);
        assert!(line.contains("· ^L filters"), "{line:?}");
        assert!(!line.contains("2026-08-17"), "{line:?}");
    }

    /// The bar drops the cue rather than cutting it, as it drops the transient
    /// semantic status.
    #[test]
    fn narrow_search_bar_drops_filter_cue_rather_than_cutting_it() {
        let app = app_with_active_filters(&[("since", "2026-08-17 13:45")]);
        let width = 20;
        let backend = TestBackend::new(width, 4);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_search_bar(frame, &app, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);
        assert_eq!(line.chars().count(), width as usize);
        assert!(!line.contains("^L"), "{line:?}");
        assert!(!line.contains("filte"), "{line:?}");
    }

    #[test]
    fn unfiltered_search_bar_points_at_no_such_key() {
        let app = semantic_searching_app("query", SemanticProgress::Complete);
        let backend = TestBackend::new(90, 4);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_search_bar(frame, &app, frame.area()))
            .unwrap();

        assert!(!row_text(&terminal, 0).contains("filters"));
    }

    #[test]
    fn active_filters_popup_names_every_filter_in_force() {
        let app = app_with_active_filters(&[
            ("since", "2026-08-17 13:45"),
            ("before", "2026-08-24 09:00"),
        ]);
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_active_filters_popup(frame, &app))
            .unwrap();

        let screen = terminal_contents(&terminal);
        assert!(screen.contains("Active search filters"), "{screen}");
        // Label and value sit in separate columns, aligned on the separator,
        // so each row is asserted as the reader sees it.
        assert!(screen.contains("since  │ 2026-08-17 13:45"), "{screen}");
        assert!(screen.contains("before │ 2026-08-24 09:00"), "{screen}");
    }

    /// The cell holding `text`'s first character on the screen, as (x, y).
    fn cell_of(terminal: &Terminal<TestBackend>, text: &str) -> (u16, u16) {
        let height = terminal.backend().buffer().area.height;
        (0..height)
            .find_map(|y| {
                let row = row_text(terminal, y);
                row.find(text)
                    .map(|byte| (row[..byte].chars().count() as u16, y))
            })
            .unwrap_or_else(|| panic!("no {text:?} on screen"))
    }

    #[test]
    fn actions_menu_marks_each_key_letter_and_selected_row() {
        let mut app = semantic_searching_app("query", SemanticProgress::Complete);
        app.set_dialog_mode_for_test(DialogMode::ActionsMenu {
            session: test_conversation().path,
            selected: Some(SessionAction::Delete),
            availability: MenuAvailability::read(|_| ActionAvailability::Available),
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();

        terminal
            .draw(|frame| render_actions_menu(frame, &app, Some(SessionAction::Delete)))
            .unwrap();

        let screen = terminal_contents(&terminal);
        for text in [
            "Actions",
            "Resume",
            "Fork",
            "Delete…",
            "Rename…",
            "F2",
            "[Esc] Cancel",
        ] {
            assert!(screen.contains(text), "{text:?} missing: {screen}");
        }
        let accent = rgb(th().accent);
        let (resume_x, resume_y) = cell_of(&terminal, "Resume");
        assert_eq!(cell_fg(&terminal, resume_x, resume_y), accent);
        assert_eq!(
            cell_fg(&terminal, resume_x + 1, resume_y),
            rgb(th().text_secondary)
        );
        let (rename_x, rename_y) = cell_of(&terminal, "Rename…");
        assert_eq!(cell_fg(&terminal, rename_x + 4, rename_y), accent, "the m");
        let (delete_x, delete_y) = cell_of(&terminal, "Delete…");
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(delete_x + 1, delete_y)].fg, rgb(th().text_primary));
        assert_eq!(buffer[(delete_x + 1, delete_y)].bg, rgb(th().selection_bg));
        assert_eq!(buffer[(delete_x - 2, delete_y)].symbol(), "▶");
    }

    #[test]
    fn actions_menu_shows_loading_fork_in_grey_in_place_of_fork() {
        let mut app = semantic_searching_app("query", SemanticProgress::Complete);
        app.set_dialog_mode_for_test(DialogMode::ActionsMenu {
            session: test_conversation().path,
            selected: Some(SessionAction::Resume),
            availability: MenuAvailability::read(|action| match action {
                SessionAction::Fork => ActionAvailability::Loading,
                _ => ActionAvailability::Available,
            }),
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();

        terminal
            .draw(|frame| render_actions_menu(frame, &app, Some(SessionAction::Resume)))
            .unwrap();

        let screen = terminal_contents(&terminal);
        assert!(!screen.contains("Fork"), "{screen}");
        let (x, y) = cell_of(&terminal, "<loading…>");
        let disabled = rgb(th().dim_label);
        assert_eq!(cell_fg(&terminal, x, y), disabled);
        assert_eq!(cell_fg(&terminal, x + 1, y), disabled);
    }

    #[test]
    fn actions_menu_shows_list_loading_beside_rename_and_delete_while_list_loads() {
        let mut app = loading_list_with_one_row();
        app.handle_key(KeyCode::Char('x'), KeyModifiers::CONTROL, 10);
        let DialogMode::ActionsMenu { selected, .. } = app.dialog_mode() else {
            panic!("`Ctrl+X` opens the actions menu on the listed row");
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();

        terminal
            .draw(|frame| render_actions_menu(frame, &app, *selected))
            .unwrap();

        for action in ["Rename…", "Delete…"] {
            let (_, y) = cell_of(&terminal, action);
            let row = row_text(&terminal, y);
            assert!(row.contains("list loading"), "{action}: {row:?}");
        }
    }

    #[test]
    fn actions_menu_greys_out_every_action_for_copy_outside_its_agents_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc123.jsonl");
        std::fs::write(
            &path,
            r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();
        let app = App::new_single_file_read(
            path,
            ToolDisplayMode::Hidden,
            false,
            KeyBindings::default(),
            test_environment(Vec::new(), None),
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();

        terminal
            .draw(|frame| render_actions_menu(frame, &app, None))
            .unwrap();

        let disabled = rgb(th().dim_label);
        for action in SessionAction::ALL {
            let (x, y) = cell_of(&terminal, action.label());
            let key_letter_x = x + action.key_position() as u16;
            assert_eq!(cell_fg(&terminal, key_letter_x, y), disabled, "{action:?}");
        }
        let screen = terminal_contents(&terminal);
        assert!(!screen.contains('▶'), "{screen}");
        assert!(
            !screen.contains("F2"),
            "a grey Rename row shows no key: {screen}"
        );
    }

    #[test]
    fn search_bar_hides_transient_semantic_status_at_narrow_width() {
        let app = semantic_searching_app("你好世界widequery", SemanticProgress::Ranking);
        let width = 24;
        let backend = TestBackend::new(width, 4);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_search_bar(frame, &app, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);
        assert_eq!(line.chars().count(), width as usize);
        assert!(!line.contains("sem ranking"), "{line:?}");
        assert!(!line.contains("sem model"), "{line:?}");
        assert!(!line.contains("sem cache"), "{line:?}");
        assert!(line.contains("1/1"), "{line:?}");
        assert_cursor_inside(&mut terminal, width);
    }

    #[test]
    fn lexical_search_bar_omits_semantic_status_at_normal_width() {
        let mut app = lexical_app_on(vec![test_conversation()], Arc::new(TestClock::default()));
        app.set_query_for_test("lexical query");
        let width = 80;
        let backend = TestBackend::new(width, 4);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_search_bar(frame, &app, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);
        assert_eq!(line.chars().count(), width as usize);
        assert!(line.contains("lexical query"), "{line:?}");
        assert!(line.contains("1/1"), "{line:?}");
        assert!(!line.contains("semantic"), "{line:?}");
        assert!(!line.contains("sem "), "{line:?}");
        assert!(!line.contains("lex "), "{line:?}");
        assert_cursor_inside(&mut terminal, width);
    }

    fn lexical_app_with_query(query: &str) -> App {
        let mut app = lexical_app_on(vec![test_conversation()], Arc::new(TestClock::default()));
        app.set_query_for_test(query);
        app.update_filter_for_test();
        app
    }

    fn draw_search_bar(app: &App) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(80, 4)).unwrap();
        terminal
            .draw(|frame| render_search_bar(frame, app, frame.area()))
            .unwrap();
        terminal
    }

    /// The search in flight has run for `elapsed` of `clock`'s time.
    fn search_running_for(app: &mut App, clock: &TestClock, elapsed: std::time::Duration) {
        app.set_search_started_at_for_test(clock.now());
        clock.advance(elapsed);
    }

    /// The query is typed but not yet filtered, so the rows and the count on
    /// screen are the previous query's.
    fn lexical_app_mid_search(query: &str, clock: Arc<TestClock>) -> App {
        let mut app = lexical_app_on(vec![test_conversation()], clock);
        app.set_query_for_test(query);
        app
    }

    #[test]
    fn search_still_running_after_spinner_delay_replaces_count_with_searching() {
        let clock = Arc::new(TestClock::default());
        let mut app = lexical_app_mid_search("m100", clock.clone());
        search_running_for(&mut app, &clock, std::time::Duration::from_secs(10));

        let line = row_text(&draw_search_bar(&app), 0);
        assert!(line.contains("searching"), "{line:?}");
        assert!(!line.contains("1/1"), "{line:?}");
    }

    #[test]
    fn search_running_past_second_counts_whole_seconds_beside_searching() {
        let clock = Arc::new(TestClock::default());
        let mut app = lexical_app_mid_search("m100", clock.clone());
        search_running_for(&mut app, &clock, std::time::Duration::from_millis(2500));

        let line = row_text(&draw_search_bar(&app), 0);
        assert!(line.contains("searching 2s"), "{line:?}");
    }

    #[test]
    fn search_running_under_second_shows_no_seconds_beside_searching() {
        let clock = Arc::new(TestClock::default());
        let mut app = lexical_app_mid_search("m100", clock.clone());
        search_running_for(&mut app, &clock, std::time::Duration::from_millis(500));

        let line = row_text(&draw_search_bar(&app), 0);
        assert!(line.contains("searching"), "{line:?}");
        assert!(!line.contains("searching 0s"), "{line:?}");
        assert!(!line.contains("1s"), "{line:?}");
    }

    #[test]
    fn search_just_dispatched_keeps_previous_count() {
        let clock = Arc::new(TestClock::default());
        let mut app = lexical_app_mid_search("m100", clock.clone());
        search_running_for(&mut app, &clock, std::time::Duration::ZERO);

        let line = row_text(&draw_search_bar(&app), 0);
        assert!(line.contains("1/1"), "{line:?}");
        assert!(!line.contains("searching"), "{line:?}");
    }

    #[test]
    fn semantic_search_still_running_keeps_its_mode_label_beside_searching() {
        let clock = Arc::new(TestClock::default());
        let mut app = semantic_searching_app_on("m100", SemanticProgress::Ranking, clock.clone());
        search_running_for(&mut app, &clock, std::time::Duration::from_secs(10));

        let line = row_text(&draw_search_bar(&app), 0);
        assert!(line.contains("sem "), "{line:?}");
        assert!(line.contains("searching"), "{line:?}");
        assert!(!line.contains("1/1"), "{line:?}");
    }

    fn render_list_contents(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render_list(frame, app, frame.area()))
            .unwrap();
        terminal_contents(&terminal)
    }

    /// Each of two zones shows the row's time in its own local time, whatever
    /// zone the machine is set to.
    #[test]
    fn rows_time_is_shown_in_zone_of_lists_clock() {
        let conversation = Conversation {
            timestamp: chrono::Utc
                .with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
                .unwrap()
                .with_timezone(&Local),
            ..test_conversation()
        };
        for (hours_east, shown) in [(9, "Jan 01, 09:00"), (-3, "Dec 31, 21:00")] {
            let offset = chrono::FixedOffset::east_opt(hours_east * 3600).unwrap();
            let clock = Arc::new(TestClock::in_zone(Zone::Fixed(offset)));
            let app = lexical_app_on(vec![conversation.clone()], clock);

            let list = render_list_contents(&app, 100, 4);

            assert!(
                list.contains(shown),
                "the row shows {shown} at {offset}:\n{list}"
            );
        }
    }

    #[test]
    fn rows_age_is_counted_to_lists_clock() {
        let last_message = Local.with_ymd_and_hms(2026, 3, 4, 10, 0, 0).unwrap();
        let conversation = Conversation {
            timestamp: last_message,
            ..test_conversation()
        };
        let clock = Arc::new(TestClock::default());
        let app = lexical_app_on(vec![conversation], clock.clone());

        clock.set_wall((last_message + chrono::Duration::hours(2)).to_utc());
        let two_hours_later = render_list_contents(&app, 100, 4);
        clock.set_wall((last_message + chrono::Duration::days(1)).to_utc());
        let a_day_later = render_list_contents(&app, 100, 4);

        assert!(
            two_hours_later.contains("2 hours ago"),
            "two hours on the list's clock show as 2 hours ago: {two_hours_later}"
        );
        assert!(
            a_day_later.contains("yesterday"),
            "a day on the list's clock shows as yesterday: {a_day_later}"
        );
    }

    /// While a search runs, the results on screen still answer the previous
    /// query, so they are highlighted and cut for it, not for the one being
    /// typed.
    #[test]
    fn rows_are_cut_for_query_their_results_answered_while_search_runs() {
        let mut conversation = test_conversation();
        let text = format!("alpha {}zeta", "x ".repeat(60));
        conversation.preview = text.clone();
        conversation.full_text = text.clone();
        conversation.search_text_lower = text;
        let mut app = lexical_app_on(vec![conversation], Arc::new(TestClock::default()));
        app.set_query_for_test("alpha");
        app.update_filter_for_test();
        app.settle_search_for_test();
        app.set_query_for_test("zeta");
        app.set_shown_results_query_for_test("alpha");

        let mid_search = render_list_contents(&app, 60, 4);
        assert!(mid_search.contains("alpha"), "{mid_search:?}");
        assert!(!mid_search.contains("zeta"), "{mid_search:?}");

        app.update_filter_for_test();
        app.settle_search_for_test();

        let landed = render_list_contents(&app, 60, 4);
        assert!(landed.contains("zeta"), "{landed:?}");
        assert!(!landed.contains("alpha"), "{landed:?}");
    }

    /// The prompt is `" ❯ "` and the label `words: `, so the query starts at
    /// column 10; `column_of` cannot find it past the non-ASCII prompt.
    const QUERY_COLUMN: u16 = 10;

    /// A listed id and a missing one color the query alike; the listed case
    /// stands for both.
    #[test]
    fn recognized_session_id_is_gold_in_search_bar() {
        let session_id = test_conversation().session_id;
        let app = lexical_app_with_query(&session_id);
        assert!(app.is_session_id_query());

        let terminal = draw_search_bar(&app);

        let line = row_text(&terminal, 0);
        assert!(line.contains(session_id.as_str()), "{line:?}");
        for x in QUERY_COLUMN..QUERY_COLUMN + session_id.len() as u16 {
            assert_eq!(cell_fg(&terminal, x, 0), rgb(th().session_id), "{line:?}");
        }
    }

    #[test]
    fn text_query_keeps_default_color_in_search_bar() {
        let app = lexical_app_with_query("lexical query");
        assert!(!app.is_session_id_query());

        let terminal = draw_search_bar(&app);

        let line = row_text(&terminal, 0);
        assert!(line.contains("lexical query"), "{line:?}");
        assert_eq!(
            cell_fg(&terminal, QUERY_COLUMN, 0),
            Color::Reset,
            "{line:?}"
        );
    }

    #[test]
    fn semantic_search_bar_keeps_query_mode_count_status_and_cursor_at_normal_width() {
        let app = semantic_searching_app(
            "vector query with enough words",
            SemanticProgress::Embedding {
                completed: 21,
                total: 42,
            },
        );
        let width = 80;
        let backend = TestBackend::new(width, 4);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_search_bar(frame, &app, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);
        assert_eq!(line.chars().count(), width as usize);
        assert!(line.contains("vector query with enough words"), "{line:?}");
        assert!(line.contains("sem 1/1"), "{line:?}");
        assert!(line.contains("1/1"), "{line:?}");
        assert!(!line.contains("sem embedding"), "{line:?}");
        assert_cursor_inside(&mut terminal, width);
    }

    fn complete_semantic_search(app: &mut App, metadata: SemanticResultMetadata) {
        let (response_tx, response_rx) = mpsc::channel();
        app.set_semantic_receiver_for_test(7, response_rx);
        response_tx
            .send(SemanticSearchMessage::Complete(SemanticSearchResponse {
                generation: 7,
                filtered: vec![0],
                metadata: HashMap::from([(0, metadata)]),
                error: None,
                progress: SemanticProgress::Complete,
                prewarm: false,
                without_turns: Default::default(),
            }))
            .unwrap();
        app.receive_search_results();
    }

    fn render_semantic_list_contents(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, app, frame.area()))
            .unwrap();

        terminal_contents(&terminal)
    }

    /// Mixed-source rows align on a label column sized from the registry. Pinning
    /// the text keeps a new provider from silently reflowing every row, and
    /// keeps the column from drifting back to a hardcoded width.
    #[test]
    fn mixed_source_rows_align_on_source_label() {
        let query = HighlightQuery::parse("");
        let frame_inputs = ListFrameInputs {
            width: 120,
            query: &query,
            stop_query: StopQuery::parse(""),
            search_mode: ListSearchMode::Lexical,
            source_label_column: Some(crate::history::provider::list_label_column_width()),
            now: a_month_later(),
        };

        for (source, project, expected) in [
            (crate::history::Source::Claude, "alpha", "CC   · alpha"),
            (crate::history::Source::Pi, "beta", "Pi   · beta"),
            (crate::history::Source::Kimi, "delta", "KIMI · delta"),
        ] {
            let mut conversation = test_conversation();
            conversation.source = source;
            conversation.project_name = Some(project.to_string());
            conversation.custom_title = None;
            conversation.summary = None;

            let row = build_list_row(&conversation, &frame_inputs, None, RowEvidence::default());

            assert_eq!(row.project, expected);
        }
    }

    #[test]
    fn list_truncates_long_project_names_on_narrow_rows() {
        let mut conversation = test_conversation();
        conversation.project_name = Some("claude-history/drop-semantic-feature-gate".to_string());

        let row = lexical_row(&conversation, 70);

        assert_eq!(row.project, "claude-history/drop-semantic…");
    }

    #[test]
    fn list_uses_available_width_for_custom_titles() {
        let mut conversation = test_conversation();
        conversation.project_name = Some("aven".to_string());
        conversation.custom_title = Some(
            "fork lineage alpha beta gamma delta epsilon zeta eta theta iota kappa lambda"
                .to_string(),
        );
        conversation.summary = Some("generated summary remains visible".to_string());

        let row = lexical_row(&conversation, 160);

        assert_eq!(
            row.custom_title_with_separator.as_deref(),
            Some(" · fork lineage alpha beta gamma delta epsilon zeta eta theta iota kappa lambda")
        );
        assert_eq!(
            row.summary_with_separator.as_deref(),
            Some(" · generated summary remains visible")
        );
        assert_eq!(row.message_count, "1 msg");
        assert_eq!(row.timestamp, "Jan 01, 00:00");
    }

    #[test]
    fn list_truncates_custom_titles_to_preserve_metadata() {
        let mut conversation = test_conversation();
        conversation.project_name = Some("aven".to_string());
        conversation.custom_title = Some(
            "fork lineage alpha beta gamma delta epsilon zeta eta theta iota kappa lambda"
                .to_string(),
        );
        conversation.summary = None;
        let width = 72;

        let row = lexical_row(&conversation, width);

        assert_eq!(
            row.custom_title_with_separator.as_deref(),
            Some(" · fork lineage alpha beta gamma delta e…")
        );
        assert_eq!(row.message_count, "1 msg");
        assert_eq!(row.timestamp, "Jan 01, 00:00");
        assert_eq!(header_width(&row), width - 1);
    }

    #[test]
    fn semantic_list_uses_conversation_preview_without_query() {
        let app = semantic_app();
        let backend = TestBackend::new(80, 8);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, &app, frame.area()))
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(
            contents.contains("lexical preview sentinel"),
            "{contents:?}"
        );
        assert!(!contents.contains("semantic visible text"), "{contents:?}");
    }

    #[test]
    fn semantic_list_uses_conversation_preview_while_query_has_no_metadata() {
        let mut app = semantic_app();
        app.set_query_for_test("sentinel");
        let backend = TestBackend::new(80, 8);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, &app, frame.area()))
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(
            contents.contains("lexical preview sentinel"),
            "{contents:?}"
        );
    }

    fn scored_semantic_metadata() -> SemanticResultMetadata {
        test_semantic_metadata_with_scores(
            "semantic evidence only",
            SemanticScoreBreakdown {
                hybrid: 1.23,
                semantic: 1.03,
                word_match: 1.0,
            },
            SemanticRationaleKind::LexicalBoosted,
        )
    }

    /// The compact metadata is the hybrid score alone; the quality label stays
    /// off the row.
    #[test]
    fn semantic_list_shows_compact_score_metadata_on_wide_rows() {
        let row = semantic_row(70, "sentinel", &scored_semantic_metadata());

        assert_eq!(row.semantic_metadata.as_deref(), Some("1.23"));
    }

    #[test]
    fn semantic_list_hides_score_metadata_on_narrow_rows() {
        let row = semantic_row(69, "sentinel", &scored_semantic_metadata());

        assert_eq!(row.semantic_metadata, None);
    }

    #[test]
    fn semantic_status_bar_keeps_hotkeys_when_result_metadata_exists() {
        let mut app = App::new_with_options(
            vec![test_conversation(), test_conversation()],
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            vec![],
            TuiSearchOptions {
                default_mode: ListSearchMode::Semantic,
            },
            test_environment(Vec::new(), None),
        );
        app.set_query_for_test("sentinel");
        let (response_tx, response_rx) = mpsc::channel();
        app.set_semantic_receiver_for_test(7, response_rx);
        response_tx
            .send(SemanticSearchMessage::Complete(SemanticSearchResponse {
                generation: 7,
                filtered: vec![1, 0],
                metadata: HashMap::from([(
                    1,
                    test_semantic_metadata_with_scores(
                        "semantic evidence only",
                        SemanticScoreBreakdown {
                            hybrid: 1.18,
                            semantic: 0.98,
                            word_match: 1.0,
                        },
                        SemanticRationaleKind::LexicalBoosted,
                    ),
                )]),
                error: None,
                progress: SemanticProgress::Complete,
                prewarm: false,
                without_turns: Default::default(),
            }))
            .unwrap();
        app.receive_search_results();
        let backend = TestBackend::new(80, 2);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list_status_bar(frame, &app, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);
        assert!(line.contains("Enter"), "{line:?}");
        assert!(line.contains("semantic·sem"), "{line:?}");
        assert!(!line.contains("sem 0.98"), "{line:?}");
        assert!(!line.contains("lex 0.20"), "{line:?}");
        assert!(!line.contains("lex boost"), "{line:?}");
    }

    /// The colour of `key` in the list's status bar.
    fn list_bar_key_fg(app: &App, key: &str) -> Color {
        let mut terminal = Terminal::new(TestBackend::new(120, 2)).unwrap();
        terminal
            .draw(|frame| render_list_status_bar(frame, app, frame.area()))
            .unwrap();
        let (x, y) = cell_of(&terminal, key);
        cell_fg(&terminal, x, y)
    }

    /// The colour of `^R` in the list's status bar.
    fn refresh_key_fg(app: &App) -> Color {
        list_bar_key_fg(app, REFRESH_KEY)
    }

    /// A list that is still loading, with one row listed.
    fn loading_list_with_one_row() -> App {
        let mut loading = App::new_loading_with_options(
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            ListFilters::default(),
            TuiSearchOptions::default(),
            test_environment(Vec::new(), None),
        );
        loading.append_conversations(vec![test_conversation()]);
        loading
    }

    #[test]
    fn open_key_is_dimmed_and_actions_key_lit_while_list_loads() {
        let loading = loading_list_with_one_row();
        let loaded = lexical_list_app();

        assert_eq!(
            ["Enter", ACTIONS_KEY].map(|key| list_bar_key_fg(&loading, key)),
            [rgb(th().dim_key), rgb(th().accent)],
            "open waits for the load; the actions menu opens"
        );
        assert_eq!(
            ["Enter", ACTIONS_KEY].map(|key| list_bar_key_fg(&loaded, key)),
            [rgb(th().accent); 2],
            "lit once it has loaded"
        );
    }

    #[test]
    fn open_and_actions_keys_are_dimmed_without_selected_row() {
        let empty = lexical_app_on(Vec::new(), Arc::new(TestClock::default()));
        let mut unmatched = lexical_list_app();
        for character in "zzz".chars() {
            unmatched.handle_key(KeyCode::Char(character), KeyModifiers::NONE, 10);
        }
        unmatched.settle_search_for_test();

        for (name, app) in [("empty list", empty), ("search without results", unmatched)] {
            assert_eq!(
                ["Enter", ACTIONS_KEY].map(|key| list_bar_key_fg(&app, key)),
                [rgb(th().dim_key); 2],
                "a press of either key does nothing: {name}"
            );
        }
    }

    #[test]
    fn refresh_key_is_lit_while_list_loads_until_a_refresh_is_requested() {
        let mut app = App::new_loading_with_options(
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            ListFilters::default(),
            TuiSearchOptions::default(),
            test_environment(Vec::new(), None),
        );
        let while_loading = refresh_key_fg(&app);

        app.request_list_refresh();

        assert_eq!(
            while_loading,
            rgb(th().accent),
            "a press requests a refresh"
        );
        assert_eq!(
            refresh_key_fg(&app),
            rgb(th().dim_key),
            "a second press would do nothing"
        );
    }

    #[test]
    fn refresh_key_is_lit_while_refresh_runs_until_another_is_requested() {
        let mut app = lexical_list_app();
        assert_eq!(refresh_key_fg(&app), rgb(th().accent));

        app.begin_refresh().unwrap();
        let while_refreshing = refresh_key_fg(&app);
        app.request_list_refresh();

        assert_eq!(
            while_refreshing,
            rgb(th().accent),
            "a press requests another refresh"
        );
        assert_eq!(
            refresh_key_fg(&app),
            rgb(th().dim_key),
            "a second press would do nothing"
        );
    }

    #[test]
    fn list_status_bar_offers_refresh_after_quit() {
        let app = lexical_list_app();
        let mut terminal = Terminal::new(TestBackend::new(160, 1)).unwrap();
        terminal
            .draw(|frame| render_list_status_bar(frame, &app, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);

        let quit = line.find("quit").unwrap_or_else(|| panic!("{line:?}"));
        let refresh = line
            .find("^R refresh")
            .unwrap_or_else(|| panic!("{line:?}"));
        assert!(quit < refresh, "{line:?}");
    }

    /// The list's status bar `width` columns wide, in lexical mode with the
    /// semantic toggle offered and the query `cache`.
    fn lexical_list_status_bar_with_semantic_toggle(width: u16) -> String {
        let mut app = App::new_with_options(
            vec![test_conversation()],
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            vec![],
            TuiSearchOptions {
                default_mode: ListSearchMode::Semantic,
            },
            test_environment(Vec::new(), None),
        );
        app.handle_key(
            crossterm::event::KeyCode::Char('t'),
            crossterm::event::KeyModifiers::CONTROL,
            10,
        );
        assert_eq!(app.list_search_mode(), ListSearchMode::Lexical);
        app.set_query_for_test("cache");
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|frame| render_list_status_bar(frame, &app, frame.area()))
            .unwrap();
        row_text(&terminal, 0).trim_end().to_owned()
    }

    #[test]
    fn list_status_bar_shows_exact_toggle_at_120_columns() {
        let line = lexical_list_status_bar_with_semantic_toggle(120);
        assert!(
            line.contains("semantic·lex  Shift+Tab exact  ?help") && line.ends_with("^R refresh"),
            "{line:?}"
        );
    }

    #[test]
    fn list_status_bar_drops_exact_toggle_whole_at_80_columns() {
        let line = lexical_list_status_bar_with_semantic_toggle(80);
        assert!(
            line.contains("semantic·lex  ?help")
                && !line.contains("Shift+Tab")
                && line.ends_with("^R refresh"),
            "{line:?}"
        );
    }

    /// A file opened directly, in the viewer at 160 columns.
    fn viewer_app(dir: &tempfile::TempDir) -> App {
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut app = App::new_single_file_read(
            path,
            ToolDisplayMode::Hidden,
            false,
            KeyBindings::default(),
            test_environment(Vec::new(), None),
        );
        app.check_view_resize(160);
        crate::tui::app::test_waits::finish_view_render(&mut app, 10);
        app
    }

    fn viewer_status_bar(app: &App) -> String {
        let AppMode::View(state) = app.app_mode() else {
            unreachable!()
        };
        let mut terminal = Terminal::new(TestBackend::new(160, 1)).unwrap();
        terminal
            .draw(|frame| render_view_status_bar(frame, app, state, frame.area()))
            .unwrap();
        row_text(&terminal, 0)
    }

    /// A highlight lasting `seconds` from `app`'s time, zero for one that has
    /// just ended, with `arrived_below` messages added below a reader at the
    /// bottom.
    fn highlight_for(app: &App, seconds: u64, arrived_below: Option<usize>) -> CountHighlight {
        CountHighlight {
            until: app.clock().now() + std::time::Duration::from_secs(seconds),
            arrived_below,
        }
    }

    /// The viewer's status bar, drawn with the count highlight set to
    /// `highlight`.
    fn status_bar_with(app: &App, highlight: Option<CountHighlight>) -> Terminal<TestBackend> {
        let state = ViewState {
            count_highlight: highlight,
            ..view_state(app).clone()
        };
        let mut terminal = Terminal::new(TestBackend::new(160, 1)).unwrap();
        terminal
            .draw(|frame| render_view_status_bar(frame, app, &state, frame.area()))
            .unwrap();
        terminal
    }

    /// The colors of the count slot's parts: its brackets and the top row's
    /// number with its `/`, then the row count.
    fn slot_colors(terminal: &Terminal<TestBackend>) -> (Vec<Color>, Vec<Color>) {
        let row = row_text(terminal, 0);
        let open = column_of(terminal, 0, "[") as usize;
        let slash = open + row[open..].find('/').unwrap();
        let close = open + row[open..].find(']').unwrap();
        let total_end = slash + 1 + row[slash + 1..close].trim_end().len();
        let plain: Vec<Color> = (open..=slash)
            .chain(std::iter::once(close))
            .filter(|&x| row.as_bytes()[x] != b' ')
            .map(|x| cell_fg(terminal, x as u16, 0))
            .collect();
        let total = (slash + 1..total_end)
            .map(|x| cell_fg(terminal, x as u16, 0))
            .collect();
        (plain, total)
    }

    #[test]
    fn bar_before_stop_at_80_columns_shows_zero_count_and_keys() {
        use crate::tui::app::{StopPosition, ViewStop, ViewStops};
        let dir = tempfile::tempdir().unwrap();
        let app = viewer_app(&dir);
        let stop_in_entry = |entry_index| ViewStop {
            place: crate::tui::viewer::StopPlace::first_of(entry_index),
            kind: crate::tui::viewer::StopBlockKind::Text,
            line: 0..1,
            rank: 0,
        };
        let state = ViewState {
            search_mode: ViewSearchMode::Active,
            search_query: "granite quarry survey".to_owned(),
            search_stops: ViewStops {
                rule: Some(crate::search::lexical::stops::StopRule::EveryTerm),
                stops: (0..37).map(stop_in_entry).collect(),
                position: StopPosition::Before(12),
                first_index: 0,
            },
            ..view_state(&app).clone()
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 1)).unwrap();
        terminal
            .draw(|frame| render_view_status_bar(frame, &app, &state, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);

        assert_eq!(
            line.trim_end(),
            "  [   1/2   ]  tools·sum Think·off info·off  │  0/37  next  Nprev  Esc clear",
            "the count, the keys to the next and previous matches, and `Esc` show; the query \
             is dropped"
        );
    }

    #[test]
    fn only_row_count_shows_in_session_id_color_until_its_highlight_ends() {
        let dir = tempfile::tempdir().unwrap();
        let app = viewer_app(&dir);
        let secondary = rgb(th().text_secondary);

        let (plain, total) =
            slot_colors(&status_bar_with(&app, Some(highlight_for(&app, 3, None))));
        assert!(plain.iter().all(|&color| color == secondary), "{plain:?}");
        assert!(!total.is_empty());
        assert!(
            total.iter().all(|&color| color == rgb(th().session_id)),
            "{total:?}"
        );

        for highlight in [Some(highlight_for(&app, 0, None)), None] {
            let (plain, total) = slot_colors(&status_bar_with(&app, highlight));
            assert!(
                plain.iter().chain(&total).all(|&color| color == secondary),
                "{highlight:?}"
            );
        }
    }

    #[test]
    fn new_messages_badge_leaves_status_bar_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let app = viewer_app(&dir);

        let with_badge = row_text(
            &status_bar_with(&app, Some(highlight_for(&app, 3, Some(2)))),
            0,
        );
        let without = row_text(
            &status_bar_with(&app, Some(highlight_for(&app, 3, None))),
            0,
        );

        assert_eq!(with_badge, without);
        assert!(!with_badge.contains('↓'), "{with_badge:?}");
    }

    const CONTENT_HEIGHT: u16 = 6;

    /// The view's content area, drawn at the bottom or the top of the
    /// session with the count highlight set to `highlight`.
    fn content_with(
        app: &App,
        at_bottom: bool,
        highlight: Option<CountHighlight>,
    ) -> Terminal<TestBackend> {
        let state = view_state(app);
        assert!(state.total_lines > CONTENT_HEIGHT as usize);
        let state = ViewState {
            scroll_offset: if at_bottom {
                state.total_lines - CONTENT_HEIGHT as usize
            } else {
                0
            },
            count_highlight: highlight,
            ..state.clone()
        };
        let mut terminal = Terminal::new(TestBackend::new(80, CONTENT_HEIGHT)).unwrap();
        let now = app.clock().now();
        terminal
            .draw(|frame| render_view_content(frame, &state, frame.area(), now))
            .unwrap();
        terminal
    }

    fn all_rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        (0..CONTENT_HEIGHT).map(|y| row_text(terminal, y)).collect()
    }

    #[test]
    fn at_bottom_new_messages_show_as_badge_on_last_content_row() {
        let dir = tempfile::tempdir().unwrap();
        let (asked, answered) = (this_year("09-26T12:00:00Z"), this_year("09-28T12:00:00Z"));
        let app = session_view(&dir, &asked, &answered);
        const BADGE: &str = "  ↓ 2 new  ";

        let terminal = content_with(&app, true, Some(highlight_for(&app, 3, Some(2))));

        let last = CONTENT_HEIGHT - 1;
        let row = row_text(&terminal, last);
        assert!(row.starts_with(BADGE), "{row:?}");
        for x in 0..BADGE.chars().count() as u16 {
            let cell = &terminal.backend().buffer()[(x, last)];
            assert_eq!(cell.fg, rgb(th().session_id), "{row:?}");
            assert_eq!(cell.bg, Color::Reset, "{row:?}");
        }
    }

    #[test]
    fn new_messages_badge_ends_with_its_highlight() {
        let dir = tempfile::tempdir().unwrap();
        let (asked, answered) = (this_year("09-26T12:00:00Z"), this_year("09-28T12:00:00Z"));
        let app = session_view(&dir, &asked, &answered);

        let expired = all_rows(&content_with(
            &app,
            true,
            Some(highlight_for(&app, 0, Some(2))),
        ));

        assert_eq!(expired, all_rows(&content_with(&app, true, None)));
    }

    #[test]
    fn scrolled_up_new_messages_show_no_badge() {
        let dir = tempfile::tempdir().unwrap();
        let (asked, answered) = (this_year("09-26T12:00:00Z"), this_year("09-28T12:00:00Z"));
        let app = session_view(&dir, &asked, &answered);

        let rows = all_rows(&content_with(
            &app,
            false,
            Some(highlight_for(&app, 3, Some(2))),
        ));

        assert_eq!(rows, all_rows(&content_with(&app, false, None)));
    }

    /// The colour of `key` in the viewer's status bar.
    fn viewer_bar_key_fg(app: &App, key: &str) -> Color {
        let AppMode::View(state) = app.app_mode() else {
            unreachable!()
        };
        let mut terminal = Terminal::new(TestBackend::new(160, 1)).unwrap();
        terminal
            .draw(|frame| render_view_status_bar(frame, app, state, frame.area()))
            .unwrap();
        let (x, y) = cell_of(&terminal, key);
        cell_fg(&terminal, x, y)
    }

    #[test]
    fn viewer_refresh_key_is_dimmed_while_its_refresh_is_requested() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_app(&dir);
        let before_press = viewer_bar_key_fg(&app, REFRESH_KEY);

        app.handle_key(
            crossterm::event::KeyCode::Char('r'),
            crossterm::event::KeyModifiers::CONTROL,
            10,
        );

        assert_eq!(before_press, rgb(th().accent));
        assert!(app.is_open_session_updating(), "the refresh is requested");
        assert_eq!(
            viewer_bar_key_fg(&app, REFRESH_KEY),
            rgb(th().dim_key),
            "a second press would do nothing"
        );
    }

    #[test]
    fn viewer_refresh_key_is_lit_while_its_refresh_runs() {
        let home = ClaudeHome::new();
        home.write("session", 0, &["hello"]);
        let environment = home.environment();
        let row = home.rows(&environment).remove(0);
        let mut app = viewer_over(row, environment);
        let press_refresh = |app: &mut App| {
            app.handle_key(
                crossterm::event::KeyCode::Char('r'),
                crossterm::event::KeyModifiers::CONTROL,
                10,
            )
        };
        press_refresh(&mut app);
        app.begin_session_refresh()
            .expect("the session's refresh begins");
        let while_running = (
            app.availability(UserAction::RefreshSession),
            viewer_bar_key_fg(&app, REFRESH_KEY),
        );

        press_refresh(&mut app);

        assert_eq!(
            while_running,
            (ActionAvailability::Queued, rgb(th().accent)),
            "a press requests another refresh"
        );
        assert!(app.is_session_refresh_requested());
    }

    #[test]
    fn viewer_status_bar_offers_refresh_after_quit() {
        let dir = tempfile::tempdir().unwrap();
        let app = viewer_app(&dir);

        let line = viewer_status_bar(&app);

        let quit = line.find("quit").unwrap_or_else(|| panic!("{line:?}"));
        let refresh = line
            .find("^R refresh")
            .unwrap_or_else(|| panic!("{line:?}"));
        assert!(quit < refresh, "{line:?}");
    }

    /// True when a press did what a hint's label names. The press turned
    /// `before` into `after` and returned `returned`.
    type LabelledAction = fn(before: &App, after: &App, returned: Option<Action>) -> bool;

    /// A hint on a bar, and the press that checks its colour.
    #[derive(Clone, Copy)]
    struct BarHint {
        /// The hint's text on the bar, starting at its key.
        text: &'static str,
        code: KeyCode,
        modifiers: KeyModifiers,
        does_labelled_action: LabelledAction,
    }

    fn query_kind(app: &App) -> QueryKind {
        match app.app_mode() {
            AppMode::List => QueryKind::of(app.query()),
            AppMode::View(state) => QueryKind::of(&state.search_query),
        }
    }

    fn switches_query_kind(before: &App, after: &App, _: Option<Action>) -> bool {
        query_kind(before) != query_kind(after)
    }

    fn toggles_help(before: &App, after: &App, _: Option<Action>) -> bool {
        let is_help = |app: &App| matches!(app.dialog_mode(), DialogMode::Help { .. });
        is_help(before) != is_help(after)
    }

    fn opens_actions_menu(before: &App, after: &App, _: Option<Action>) -> bool {
        !before.is_actions_menu_open() && after.is_actions_menu_open()
    }

    fn quits(_: &App, _: &App, returned: Option<Action>) -> bool {
        matches!(returned, Some(Action::Quit))
    }

    /// True when the search's current stop is now the one `step` gave
    /// before the press.
    fn moves_to_stop(before: &App, after: &App, step: fn(&ViewStops) -> Option<usize>) -> bool {
        let index = step(&view_state(before).search_stops);
        index.is_some() && view_state(after).search_stops.current_index() == index
    }

    /// The hints on the bar of [`lexical_list_app`].
    const LIST_HINTS: [BarHint; 6] = [
        BarHint {
            text: "Enter",
            code: KeyCode::Enter,
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| !before.is_opening() && after.is_opening(),
        },
        BarHint {
            text: ACTIONS_KEY,
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::CONTROL,
            does_labelled_action: opens_actions_menu,
        },
        BarHint {
            text: "Shift+Tab",
            code: KeyCode::BackTab,
            modifiers: KeyModifiers::SHIFT,
            does_labelled_action: switches_query_kind,
        },
        HELP_HINT,
        BarHint {
            text: "Esc quit",
            code: KeyCode::Esc,
            modifiers: KeyModifiers::NONE,
            does_labelled_action: quits,
        },
        BarHint {
            text: REFRESH_KEY,
            code: KeyCode::Char('r'),
            modifiers: KeyModifiers::CONTROL,
            does_labelled_action: |_, _, returned| matches!(returned, Some(Action::Refresh)),
        },
    ];

    const HELP_HINT: BarHint = BarHint {
        text: "?help",
        code: HELP_KEY,
        modifiers: KeyModifiers::NONE,
        does_labelled_action: toggles_help,
    };

    /// The hints on the bar of [`viewer_app`] while its search is closed.
    const VIEWER_HINTS: [BarHint; 10] = [
        BarHint {
            text: "tools·",
            code: KeyCode::Char('t'),
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| {
                view_state(before).tool_display != view_state(after).tool_display
            },
        },
        BarHint {
            text: "Think·",
            code: KeyCode::Char('T'),
            modifiers: KeyModifiers::SHIFT,
            does_labelled_action: |before, after, _| {
                view_state(before).show_thinking != view_state(after).show_thinking
            },
        },
        BarHint {
            text: "info·",
            code: KeyCode::Char('i'),
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| {
                view_state(before).show_timing != view_state(after).show_timing
            },
        },
        HELP_HINT,
        BarHint {
            text: "/search",
            code: KeyCode::Char('/'),
            modifiers: KeyModifiers::NONE,
            does_labelled_action: opens_search_line,
        },
        BarHint {
            text: "export",
            code: KeyCode::Char('e'),
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| {
                let is_export_menu =
                    |app: &App| matches!(app.dialog_mode(), DialogMode::ExportMenu { .. });
                !is_export_menu(before) && is_export_menu(after)
            },
        },
        BarHint {
            text: "yank",
            code: KeyCode::Char('y'),
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| {
                let is_yank_menu =
                    |app: &App| matches!(app.dialog_mode(), DialogMode::YankMenu { .. });
                !is_yank_menu(before) && is_yank_menu(after)
            },
        },
        BarHint {
            text: ACTIONS_KEY,
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::CONTROL,
            does_labelled_action: opens_actions_menu,
        },
        BarHint {
            text: "quit",
            code: KeyCode::Char('q'),
            modifiers: KeyModifiers::NONE,
            does_labelled_action: quits,
        },
        BarHint {
            text: REFRESH_KEY,
            code: KeyCode::Char('r'),
            modifiers: KeyModifiers::CONTROL,
            does_labelled_action: |before, after, _| {
                !before.is_open_session_updating() && after.is_open_session_updating()
            },
        },
    ];

    /// The mode hints on the viewer's bar: tools, thinking and info.
    const VIEWER_MODE_HINTS: [BarHint; 3] = [VIEWER_HINTS[0], VIEWER_HINTS[1], VIEWER_HINTS[2]];

    fn opens_search_line(before: &App, after: &App, _: Option<Action>) -> bool {
        view_state(before).search_mode != ViewSearchMode::Typing
            && view_state(after).search_mode == ViewSearchMode::Typing
    }

    /// The hints after the query on the viewer's bar once its search has
    /// stops: `n`, `N`, the key to the other kind of query, and `Esc`.
    const VIEWER_SEARCH_KEY_HINTS: [BarHint; 4] = [
        BarHint {
            text: "next",
            code: KeyCode::Char('n'),
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| {
                moves_to_stop(before, after, ViewStops::next_index)
            },
        },
        BarHint {
            text: "Nprev",
            code: KeyCode::Char('N'),
            modifiers: KeyModifiers::SHIFT,
            does_labelled_action: |before, after, _| {
                moves_to_stop(before, after, ViewStops::previous_index)
            },
        },
        BarHint {
            text: "Shift+Tab",
            code: KeyCode::BackTab,
            modifiers: KeyModifiers::SHIFT,
            does_labelled_action: switches_query_kind,
        },
        BarHint {
            text: "Esc",
            code: KeyCode::Esc,
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| {
                view_state(before).search_mode != ViewSearchMode::Off
                    && view_state(after).search_mode == ViewSearchMode::Off
            },
        },
    ];

    /// The hint of the viewer's search query: `/` and its kind.
    const VIEWER_SEARCH_QUERY_HINT: BarHint = BarHint {
        text: "/ words:",
        code: KeyCode::Char('/'),
        modifiers: KeyModifiers::NONE,
        does_labelled_action: opens_search_line,
    };

    /// The texts of `hints` lit on `key_fg`'s bar over the app `make`
    /// builds; `make` builds it again for each press. Fails unless each hint
    /// is lit exactly when a press of its key does what its label names.
    fn checked_lit_hints(
        hints: &[BarHint],
        make: impl Fn() -> App,
        key_fg: fn(&App, &str) -> Color,
    ) -> Vec<&'static str> {
        hints
            .iter()
            .filter_map(|hint| {
                let before = make();
                let mut after = make();
                let is_lit = key_fg(&after, hint.text) == rgb(th().accent);
                let returned = after.handle_key(hint.code, hint.modifiers, 10);
                assert_eq!(
                    is_lit,
                    (hint.does_labelled_action)(&before, &after, returned),
                    "{} is lit exactly when a press of its key does what its label names",
                    hint.text
                );
                is_lit.then_some(hint.text)
            })
            .collect()
    }

    /// The app `make` builds, with `dialog` open over it.
    fn under(dialog: DialogMode, make: impl Fn() -> App) -> impl Fn() -> App {
        move || {
            let mut app = make();
            app.set_dialog_mode_for_test(dialog.clone());
            app
        }
    }

    /// The viewer on [`session_view`]'s session, its search for `query` open
    /// on the stops it found.
    fn searching_session_view(dir: &tempfile::TempDir, query: &str) -> App {
        let mut app = session_view(
            dir,
            &this_year("09-26T12:00:00Z"),
            &this_year("09-28T12:00:00Z"),
        );
        app.handle_key(KeyCode::Char('/'), KeyModifiers::NONE, 10);
        for character in query.chars() {
            app.handle_key(KeyCode::Char(character), KeyModifiers::NONE, 10);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE, 10);
        crate::tui::app::test_waits::finish_view_search(&mut app);
        app
    }

    /// [`searching_session_view`] for `line`, which its session holds more
    /// than once.
    fn searching_line(dir: &tempfile::TempDir) -> App {
        let app = searching_session_view(dir, "line");
        assert!(
            view_state(&app).search_stops.stops.len() > 1,
            "`n` and `N` move between two stops or more"
        );
        app
    }

    #[test]
    fn viewer_next_and_prev_hints_are_lit_while_search_has_stops() {
        let dir = tempfile::tempdir().unwrap();
        let next_and_prev = &VIEWER_SEARCH_KEY_HINTS[..2];
        let without_match = || {
            let app = searching_session_view(&dir, "zzzz");
            assert!(view_state(&app).search_stops.stops.is_empty(), "0/0");
            app
        };

        let with_stops =
            checked_lit_hints(next_and_prev, || searching_line(&dir), viewer_bar_key_fg);
        let at_no_stop = checked_lit_hints(next_and_prev, without_match, viewer_bar_key_fg);

        assert_eq!(with_stops, ["next", "Nprev"]);
        assert_eq!(at_no_stop, Vec::<&str>::new());
    }

    /// The texts of `hints` drawn in the dimmed key colour on `app`'s bar.
    fn dimmed_hints(
        app: &App,
        hints: &[BarHint],
        key_fg: fn(&App, &str) -> Color,
    ) -> Vec<&'static str> {
        hints
            .iter()
            .map(|hint| hint.text)
            .filter(|text| key_fg(app, text) == rgb(th().dim_key))
            .collect()
    }

    #[test]
    fn list_hints_under_help_are_lit_for_help_key_alone() {
        let help = under(DialogMode::Help { scroll: 0 }, lexical_list_app);

        let lit = checked_lit_hints(&LIST_HINTS, help, list_bar_key_fg);

        assert_eq!(lit, ["?help"]);
    }

    #[test]
    fn viewer_hints_under_help_are_lit_for_help_key_alone() {
        let dir = tempfile::tempdir().unwrap();
        let help = under(DialogMode::Help { scroll: 0 }, || viewer_app(&dir));

        let lit = checked_lit_hints(&VIEWER_HINTS, help, viewer_bar_key_fg);

        assert_eq!(lit, ["?help"]);
    }

    #[test]
    fn viewer_search_hints_under_help_are_dimmed() {
        let dir = tempfile::tempdir().unwrap();
        let help = under(DialogMode::Help { scroll: 0 }, || searching_line(&dir));

        let query_lit = checked_lit_hints(&[VIEWER_SEARCH_QUERY_HINT], &help, viewer_bar_key_fg);
        let keys_lit = checked_lit_hints(&VIEWER_SEARCH_KEY_HINTS, &help, viewer_bar_key_fg);

        assert_eq!([query_lit, keys_lit], [Vec::<&str>::new(), Vec::new()]);
    }

    #[test]
    fn list_esc_hint_names_clear_while_query_has_text() {
        let esc_clear = BarHint {
            text: "Esc clear",
            code: KeyCode::Esc,
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| {
                !before.query().is_empty() && after.query().is_empty()
            },
        };
        let [_, _, _, _, esc_quit, _] = LIST_HINTS;
        let with_query = || {
            let mut app = lexical_list_app();
            app.handle_key(KeyCode::Char('a'), KeyModifiers::NONE, 10);
            app
        };

        let without_text = checked_lit_hints(&[esc_quit], lexical_list_app, list_bar_key_fg);
        let with_text = checked_lit_hints(&[esc_clear], with_query, list_bar_key_fg);
        let with_text_under_help = checked_lit_hints(
            &[esc_clear],
            under(DialogMode::Help { scroll: 0 }, with_query),
            list_bar_key_fg,
        );

        assert_eq!(without_text, ["Esc quit"]);
        assert_eq!(with_text, ["Esc clear"]);
        assert_eq!(with_text_under_help, Vec::<&str>::new());
    }

    #[test]
    fn list_hints_under_popups_any_key_closes_are_dimmed() {
        for popup in [DialogMode::ActiveFilters, DialogMode::SemanticDebug] {
            let lit = checked_lit_hints(
                &LIST_HINTS,
                under(popup.clone(), lexical_list_app),
                list_bar_key_fg,
            );

            assert_eq!(lit, Vec::<&str>::new(), "{popup:?}");
        }
    }

    #[test]
    fn viewer_search_line_dims_hints_for_keys_typed_into_query() {
        let dir = tempfile::tempdir().unwrap();
        let typing = || {
            let mut app = searching_line(&dir);
            app.handle_key(KeyCode::Char('/'), KeyModifiers::NONE, 10);
            app
        };

        let modes_lit = checked_lit_hints(&VIEWER_MODE_HINTS, typing, viewer_bar_key_fg);
        let keys_lit = checked_lit_hints(&VIEWER_SEARCH_KEY_HINTS, typing, viewer_bar_key_fg);

        assert_eq!(modes_lit, Vec::<&str>::new());
        assert_eq!(keys_lit, ["Shift+Tab", "Esc"]);
    }

    /// A list that is still loading, filtered to its workspace and in
    /// semantic mode: the scope and the semantic toggles on its bar are on.
    fn list_with_toggles_on() -> App {
        let mut app = App::new_loading_with_options(
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            ListFilters {
                workspace_filter: true,
                workspace: Some(crate::history::workspace::tests::workspace_at_home(
                    Path::new("/tmp/project"),
                )),
                ..ListFilters::default()
            },
            TuiSearchOptions {
                default_mode: ListSearchMode::Semantic,
            },
            test_environment(Vec::new(), None),
        );
        app.append_conversations(vec![test_conversation()]);
        app
    }

    const TOGGLE_HINTS: [BarHint; 2] = [
        BarHint {
            text: "Tab·",
            code: KeyCode::Tab,
            modifiers: KeyModifiers::NONE,
            does_labelled_action: |before, after, _| {
                before.workspace_filter() != after.workspace_filter()
            },
        },
        BarHint {
            text: "Ctrl+T",
            code: KeyCode::Char('t'),
            modifiers: KeyModifiers::CONTROL,
            does_labelled_action: |before, after, _| {
                before.list_search_mode() != after.list_search_mode()
            },
        },
    ];

    /// The colour of the value after `toggle`'s text on the list's bar.
    fn toggle_value_fg(app: &App, toggle: &str) -> Color {
        let mut terminal = Terminal::new(TestBackend::new(120, 2)).unwrap();
        terminal
            .draw(|frame| render_list_status_bar(frame, app, frame.area()))
            .unwrap();
        let (x, y) = cell_of(&terminal, toggle);
        cell_fg(&terminal, x + toggle.chars().count() as u16, y)
    }

    #[test]
    fn scope_and_semantic_toggles_are_dimmed_with_their_values_under_dialogs() {
        let session = test_conversation().path;
        let [actions_menu, name_box] = dialogs_with_key_hints(&session);
        let toggles = ["Tab·", "semantic·"];
        assert_eq!(
            checked_lit_hints(&TOGGLE_HINTS, list_with_toggles_on, list_bar_key_fg),
            ["Tab·", "Ctrl+T"]
        );
        assert_eq!(
            toggles.map(|toggle| toggle_value_fg(&list_with_toggles_on(), toggle)),
            [rgb(th().accent); 2],
            "a toggle that is on shows its value in the accent colour"
        );

        for dialog in [
            DialogMode::Help { scroll: 0 },
            actions_menu,
            name_box,
            DialogMode::ActiveFilters,
            DialogMode::SemanticDebug,
        ] {
            let under_dialog = under(dialog.clone(), list_with_toggles_on);

            let lit = checked_lit_hints(&TOGGLE_HINTS, &under_dialog, list_bar_key_fg);

            assert_eq!(lit, Vec::<&str>::new(), "{dialog:?}");
            assert_eq!(
                toggles.map(|toggle| toggle_value_fg(&under_dialog(), toggle)),
                [rgb(th().dim_label); 2],
                "{dialog:?}"
            );
        }
    }

    const FILTERS_HINT: BarHint = BarHint {
        text: "^L",
        code: KeyCode::Char('l'),
        modifiers: KeyModifiers::CONTROL,
        does_labelled_action: |before, after, _| {
            let is_filters = |app: &App| app.dialog_mode() == &DialogMode::ActiveFilters;
            !is_filters(before) && is_filters(after)
        },
    };

    /// The colour of `key` in the list's search bar.
    fn search_bar_key_fg(app: &App, key: &str) -> Color {
        let mut terminal = Terminal::new(TestBackend::new(90, 4)).unwrap();
        terminal
            .draw(|frame| render_search_bar(frame, app, frame.area()))
            .unwrap();
        let (x, y) = cell_of(&terminal, key);
        cell_fg(&terminal, x, y)
    }

    #[test]
    fn filters_cue_is_dimmed_under_dialogs() {
        let filtered = || app_with_active_filters(&[("since", "2026-08-17 13:45")]);
        let session = test_conversation().path;
        let [actions_menu, name_box] = dialogs_with_key_hints(&session);
        assert_eq!(
            checked_lit_hints(&[FILTERS_HINT], filtered, search_bar_key_fg),
            ["^L"]
        );

        for dialog in [
            DialogMode::Help { scroll: 0 },
            actions_menu,
            name_box,
            DialogMode::ActiveFilters,
            DialogMode::SemanticDebug,
        ] {
            let lit = checked_lit_hints(
                &[FILTERS_HINT],
                under(dialog.clone(), filtered),
                search_bar_key_fg,
            );

            assert_eq!(lit, Vec::<&str>::new(), "{dialog:?}");
        }
    }

    /// The dialogs showing their own key hints, opened on `session`.
    fn dialogs_with_key_hints(session: &Path) -> [DialogMode; 2] {
        [
            DialogMode::ActionsMenu {
                session: session.to_owned(),
                selected: Some(SessionAction::Resume),
                availability: MenuAvailability::read(|_| ActionAvailability::Available),
            },
            DialogMode::Rename {
                session: session.to_owned(),
                input: String::new(),
                cursor: 0,
            },
        ]
    }

    #[test]
    fn list_hints_are_dimmed_under_dialogs_showing_their_own_key_hints() {
        let mut app = lexical_list_app();
        let session = test_conversation().path;
        let [actions_menu, name_box] = dialogs_with_key_hints(&session);

        for dialog in [actions_menu, name_box] {
            app.set_dialog_mode_for_test(dialog.clone());

            assert_eq!(
                dimmed_hints(&app, &LIST_HINTS, list_bar_key_fg),
                LIST_HINTS.map(|hint| hint.text),
                "{dialog:?}"
            );
        }
    }

    #[test]
    fn viewer_hints_are_dimmed_under_dialogs_showing_their_own_key_hints() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_app(&dir);
        let session = view_state(&app).conversation_path.clone();
        let [actions_menu, name_box] = dialogs_with_key_hints(&session);

        for dialog in [
            actions_menu,
            name_box,
            DialogMode::ExportMenu { selected: 0 },
            DialogMode::YankMenu { selected: 0 },
        ] {
            app.set_dialog_mode_for_test(dialog.clone());

            assert_eq!(
                dimmed_hints(&app, &VIEWER_HINTS, viewer_bar_key_fg),
                VIEWER_HINTS.map(|hint| hint.text),
                "{dialog:?}"
            );
        }
    }

    /// The column, counted in characters, where `needle` starts in `row`.
    fn char_column(row: &str, needle: &str) -> usize {
        let byte = row
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} in {row:?}"));
        row[..byte].chars().count()
    }

    /// The bar for `app` before `Ctrl+R`, then after it: at the request,
    /// 100 ms after it and 1.1 s after it, as the event loop notes the update
    /// on each pass.
    fn bars_around_refresh(app: &mut App) -> [String; 4] {
        let before = viewer_status_bar(app);
        app.handle_key(
            crossterm::event::KeyCode::Char('r'),
            crossterm::event::KeyModifiers::CONTROL,
            10,
        );
        let mut bar_after = |pause_ms: u64| {
            app.clock()
                .sleep(std::time::Duration::from_millis(pause_ms));
            app.note_open_session_update();
            viewer_status_bar(app)
        };
        [before, bar_after(0), bar_after(100), bar_after(1000)]
    }

    /// `label` after `Ctrl+R` in `app`: the modes until 100 ms, then the
    /// spinner and `label` in their place, and the seconds from 1 s, with
    /// `│` and the keys kept.
    fn assert_refresh_status_takes_mode_cell(app: &mut App, label: &str) {
        let [before, at_request, spinning, counting] = bars_around_refresh(app);

        assert!(
            at_request.contains("tools·") && !at_request.contains(label),
            "nothing new before 100 ms: {at_request:?}"
        );
        assert!(
            spinning.contains(&format!("⠙ {label}")) && !spinning.contains("tools·"),
            "the status takes the modes' place: {spinning:?}"
        );
        assert!(
            counting.contains(&format!("⠸ {label} 1s")),
            "the seconds show from 1 s: {counting:?}"
        );
        assert_eq!(
            [&spinning, &counting].map(|row| char_column(row, "│")),
            [char_column(&before, "│"); 2],
            "`│` keeps its column"
        );
        assert!(
            counting.contains("quit") && counting.contains("^R refresh"),
            "the keys stay: {counting:?}"
        );
    }

    #[test]
    fn refresh_of_file_opened_directly_shows_refreshing_in_mode_cell() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_app(&dir);

        assert_refresh_status_takes_mode_cell(&mut app, "refreshing");
    }

    #[test]
    fn refresh_of_cached_copy_shows_updating_in_mode_cell() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            r#"{"type":"user","message":{"role":"user","content":"hello"}}"#.to_owned() + "\n",
        )
        .unwrap();
        let mut app = viewer_on_cached_session(&path, 80);

        assert_refresh_status_takes_mode_cell(&mut app, "updating");
    }

    #[test]
    fn rows_waiting_for_another_rearviews_refresh_label_list_and_viewer() {
        let another_refresh = AwaitedRefresh::AnotherRearview(OtherRearview::Refreshing);
        let mut list = lexical_list_app();
        list.await_refresh_for_test(std::iter::empty(), another_refresh);
        let dir = tempfile::tempdir().unwrap();
        let mut viewer = viewer_app(&dir);
        let AppMode::View(state) = viewer.app_mode() else {
            unreachable!()
        };
        let open_path = state.conversation_path.clone();
        viewer.await_refresh_for_test([open_path], another_refresh);

        let bottom = row_text(&draw_list_mode(&list), BOTTOM_BAR_ROW);
        let viewer_line = viewer_status_bar(&viewer);

        assert!(
            bottom.contains(ANOTHER_REFRESH_LABEL),
            "the list's bottom bar shows the refresh label: {bottom:?}"
        );
        assert!(
            viewer_line.contains(ANOTHER_REFRESH_LABEL),
            "the viewer's bottom bar shows the refresh label: {viewer_line:?}"
        );
    }

    #[test]
    fn load_waiting_for_another_rearview_names_its_refresh_or_rebuild() {
        let mut app = lexical_list_app();

        app.set_cache_wait(Some(OtherRearview::Refreshing));
        let refreshing = row_text(&draw_list_mode(&app), BOTTOM_BAR_ROW);
        app.set_cache_wait(Some(OtherRearview::Rebuilding));
        let rebuilding = row_text(&draw_list_mode(&app), BOTTOM_BAR_ROW);

        assert!(
            refreshing.contains(ANOTHER_REFRESH_LABEL),
            "the bottom bar names another rearview's refresh: {refreshing:?}"
        );
        assert!(
            rebuilding.contains(ANOTHER_REBUILD_LABEL),
            "the bottom bar names another rearview's rebuild: {rebuilding:?}"
        );
    }

    #[test]
    fn rows_waiting_for_this_processs_own_refresh_dont_show_refresh_label() {
        let mut list = lexical_list_app();
        list.await_refresh_for_test(std::iter::empty(), AwaitedRefresh::ThisProcess);
        let dir = tempfile::tempdir().unwrap();
        let mut viewer = viewer_app(&dir);
        viewer.await_refresh_for_test(std::iter::empty(), AwaitedRefresh::ThisProcess);

        let bottom = row_text(&draw_list_mode(&list), BOTTOM_BAR_ROW);
        let viewer_line = viewer_status_bar(&viewer);

        assert!(
            !bottom.contains(ANOTHER_REFRESH_LABEL),
            "the list's bottom bar doesn't show the refresh label: {bottom:?}"
        );
        assert!(
            bottom.contains("Enter"),
            "the list's bottom bar shows its keys: {bottom:?}"
        );
        assert!(
            !viewer_line.contains(ANOTHER_REFRESH_LABEL),
            "the viewer's bottom bar doesn't show the refresh label: {viewer_line:?}"
        );
        assert!(
            viewer_line.contains("quit"),
            "the viewer's bottom bar shows its keys: {viewer_line:?}"
        );
    }

    /// The status message the rename key shows while a list refresh runs.
    const LIST_MESSAGE: &str = "Rename is unavailable while the list refreshes";

    /// Show [`LIST_MESSAGE`] on `app`'s list: press the rename key while a
    /// list refresh runs.
    fn show_list_message(app: &mut App) {
        app.begin_refresh().unwrap();
        app.handle_key(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
            10,
        );
    }

    /// The end of the status message the path display (`p`) shows in the
    /// viewer of [`viewer_app`]: the file's name.
    const VIEWER_MESSAGE: &str = "session.jsonl";

    /// Show [`VIEWER_MESSAGE`] on `app`'s viewer through the path display.
    fn show_viewer_message(app: &mut App) {
        app.handle_key(
            crossterm::event::KeyCode::Char('p'),
            crossterm::event::KeyModifiers::NONE,
            10,
        );
    }

    fn list_bottom_bar(app: &App) -> String {
        row_text(&draw_list_mode(app), BOTTOM_BAR_ROW)
    }

    fn assert_bar_shows(bar: &str, winner: &str, loser: &str) {
        assert!(
            bar.contains(winner) && !bar.contains(loser),
            "{winner:?} shows, not {loser:?}: {bar:?}"
        );
    }

    #[test]
    fn list_bar_shows_opening_over_status_message() {
        let mut app = lexical_list_app();
        show_list_message(&mut app);
        assert!(app.request_open());

        assert_bar_shows(&list_bottom_bar(&app), "Opening…", LIST_MESSAGE);
    }

    #[test]
    fn list_bar_shows_held_exit_over_status_message() {
        let mut app = lexical_list_app();
        show_list_message(&mut app);
        app.hold_exit();

        assert_bar_shows(
            &list_bottom_bar(&app),
            "Renaming before leaving…",
            LIST_MESSAGE,
        );
    }

    #[test]
    fn list_bar_shows_status_message_over_another_rearviews_refresh() {
        let mut app = lexical_list_app();
        show_list_message(&mut app);
        app.set_cache_wait(Some(OtherRearview::Refreshing));

        assert_bar_shows(&list_bottom_bar(&app), LIST_MESSAGE, ANOTHER_REFRESH_LABEL);
    }

    #[test]
    fn list_bar_shows_delete_prompt_over_delete_progress() {
        let mut app = lexical_app_on(
            vec![test_conversation(), other_conversation()],
            Arc::new(TestClock::default()),
        );
        app.request_delete(&other_conversation().path);
        app.set_dialog_mode_for_test(DialogMode::ConfirmDelete {
            session: test_conversation().path,
        });

        assert_bar_shows(&list_bottom_bar(&app), "Delete \"", "Deleting…");
    }

    /// A second session for [`test_conversation`]'s list, a year older.
    fn other_conversation() -> Conversation {
        Conversation {
            session_id: "other".to_owned(),
            path: PathBuf::from("/tmp/other.jsonl"),
            timestamp: Local.with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
            ..test_conversation()
        }
    }

    #[test]
    fn list_bar_shows_another_rearviews_refresh_over_delete_progress() {
        let mut app = lexical_list_app();
        app.request_delete(&test_conversation().path);
        app.set_cache_wait(Some(OtherRearview::Refreshing));

        assert_bar_shows(&list_bottom_bar(&app), ANOTHER_REFRESH_LABEL, "Deleting…");
    }

    #[test]
    fn list_bar_shows_delete_progress_over_semantic_embedding() {
        let mut app = semantic_searching_app(
            "sentinel",
            SemanticProgress::Embedding {
                completed: 21,
                total: 42,
            },
        );
        app.request_delete(&test_conversation().path);

        assert_bar_shows(&list_bottom_bar(&app), "Deleting…", "sem embedding");
    }

    #[test]
    fn viewer_bar_shows_held_exit_over_open_sessions_label() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_waiting_for_another_rearview(&dir);
        app.hold_exit();

        assert_bar_shows(
            &viewer_status_bar(&app),
            "Renaming before leaving…",
            ANOTHER_REFRESH_LABEL,
        );
    }

    #[test]
    fn viewer_bar_shows_status_message_over_open_sessions_label_for_three_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_waiting_for_another_rearview(&dir);
        show_viewer_message(&mut app);
        let with_message = viewer_status_bar(&app);
        app.clock()
            .sleep(std::time::Duration::from_secs(3) - std::time::Duration::from_millis(1));
        let at_its_last_millisecond = viewer_status_bar(&app);
        app.clock().sleep(std::time::Duration::from_millis(1));

        assert_bar_shows(&with_message, VIEWER_MESSAGE, ANOTHER_REFRESH_LABEL);
        assert_bar_shows(
            &at_its_last_millisecond,
            VIEWER_MESSAGE,
            ANOTHER_REFRESH_LABEL,
        );
        assert_bar_shows(
            &viewer_status_bar(&app),
            ANOTHER_REFRESH_LABEL,
            VIEWER_MESSAGE,
        );
    }

    #[test]
    fn viewer_bar_shows_loading_over_another_rearviews_refresh_of_other_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut app = App::new_single_file(
            DirectFile {
                typed: path.clone(),
                canonical: path,
            },
            ToolDisplayMode::Hidden,
            false,
            KeyBindings::default(),
            test_environment(Vec::new(), None),
        );
        app.set_cache_wait(Some(OtherRearview::Refreshing));

        assert_bar_shows(
            &viewer_status_bar(&app),
            LOADING_SESSION_LABEL,
            ANOTHER_REFRESH_LABEL,
        );
    }

    #[test]
    fn viewer_bar_shows_status_message_over_another_rearviews_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = viewer_app(&dir);
        app.set_cache_wait(Some(OtherRearview::Refreshing));
        show_viewer_message(&mut app);

        assert_bar_shows(
            &viewer_status_bar(&app),
            VIEWER_MESSAGE,
            ANOTHER_REFRESH_LABEL,
        );
    }

    #[test]
    fn viewer_bar_shows_its_keys_over_delete_progress_and_semantic_prewarm() {
        let dir = tempfile::tempdir().unwrap();
        let opened = Conversation {
            path: dir.path().join("opened.jsonl"),
            ..test_conversation()
        };
        std::fs::write(
            &opened.path,
            concat!(
                r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"hello"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut app = App::new_with_options(
            vec![opened.clone(), other_conversation()],
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            vec![],
            TuiSearchOptions {
                default_mode: ListSearchMode::Semantic,
            },
            environment_on(Arc::new(TestClock::default())),
        );
        let (progress, progress_receiver) = mpsc::channel();
        app.set_semantic_receiver_for_test(7, progress_receiver);
        app.set_semantic_prewarm_generation_for_test(7);
        progress
            .send(SemanticSearchMessage::Progress {
                generation: 7,
                progress: SemanticProgress::Embedding {
                    completed: 21,
                    total: 42,
                },
            })
            .unwrap();
        app.receive_search_results();
        let list_with_prewarm = list_bottom_bar(&app);
        app.request_delete(&other_conversation().path);
        let list_with_delete = list_bottom_bar(&app);
        assert!(app.request_open());
        assert!(crate::tui::app::test_waits::finish_pending_open(
            &mut app, 160
        ));

        assert!(
            list_with_prewarm.contains("sem embedding") && list_with_delete.contains("Deleting…"),
            "the prewarm and the delete run: {list_with_prewarm:?}, {list_with_delete:?}"
        );
        let AppMode::View(state) = app.app_mode() else {
            panic!("the viewer opens");
        };
        assert_eq!(state.conversation_path, opened.path);
        let bar = viewer_status_bar(&app);
        assert!(
            bar.contains("quit") && !bar.contains("Deleting…") && !bar.contains("sem embedding"),
            "{bar:?}"
        );
    }

    /// A viewer whose open session waits for another rearview's refresh.
    fn viewer_waiting_for_another_rearview(dir: &tempfile::TempDir) -> App {
        let mut app = viewer_app(dir);
        let AppMode::View(state) = app.app_mode() else {
            unreachable!()
        };
        let open_path = state.conversation_path.clone();
        app.await_refresh_for_test(
            [open_path],
            AwaitedRefresh::AnotherRearview(OtherRearview::Refreshing),
        );
        let bar = viewer_status_bar(&app);
        assert!(bar.contains(ANOTHER_REFRESH_LABEL), "{bar:?}");
        app
    }

    /// The list's search bar for `app`, 80 columns wide.
    fn list_search_bar(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 2)).unwrap();
        terminal
            .draw(|frame| render_search_bar(frame, app, frame.area()))
            .unwrap();
        row_text(&terminal, 0)
    }

    /// Starts a search on `app` two seconds ago.
    fn start_search_two_seconds_ago(app: &mut App) {
        app.set_search_started_at_for_test(app.clock().now());
        app.clock().sleep(std::time::Duration::from_secs(2));
    }

    #[test]
    fn search_bar_shows_load_progress_over_search_spinner() {
        let mut app = App::new_loading_with_options(
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            ListFilters::default(),
            TuiSearchOptions::default(),
            test_environment(Vec::new(), None),
        );
        start_search_two_seconds_ago(&mut app);

        assert_bar_shows(&list_search_bar(&app), "Loading", "searching");
    }

    #[test]
    fn search_bar_shows_search_spinner_over_refreshing() {
        let mut app = lexical_list_app();
        app.begin_refresh().unwrap();
        start_search_two_seconds_ago(&mut app);

        assert_bar_shows(&list_search_bar(&app), "searching 2s", "refreshing…");
    }

    #[test]
    fn search_bar_shows_refreshing_over_result_count() {
        let mut app = lexical_list_app();
        app.begin_refresh().unwrap();

        assert_bar_shows(&list_search_bar(&app), "refreshing…", "1/1");
    }

    fn lexical_list_app() -> App {
        lexical_app_on(vec![test_conversation()], Arc::new(TestClock::default()))
    }

    /// Draw the whole list mode on an 80x12 terminal: the bottom bar is row
    /// 10 and the first list row is row 3.
    fn draw_list_mode(app: &App) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| render_list_mode(frame, app)).unwrap();
        terminal
    }

    const BOTTOM_BAR_ROW: u16 = 10;
    const FIRST_LIST_ROW: u16 = 3;

    /// The colour of the project name on the first list row. The border and
    /// the row indicator before it are one column each.
    fn project_name_fg(terminal: &Terminal<TestBackend>) -> Color {
        let row = row_text(terminal, FIRST_LIST_ROW);
        let offset = row
            .find("project sentinel")
            .unwrap_or_else(|| panic!("no project name in {row:?}"));
        let column = row[..offset].chars().count() as u16;
        cell_fg(terminal, column, FIRST_LIST_ROW)
    }

    #[test]
    fn pending_open_dims_list_and_labels_bottom_bar_opening() {
        let mut app = lexical_list_app();
        assert!(app.request_open());
        let terminal = draw_list_mode(&app);

        let bottom = row_text(&terminal, BOTTOM_BAR_ROW);
        assert!(bottom.contains("Opening…"), "{bottom:?}");
        assert!(!bottom.contains("Enter"), "{bottom:?}");
        assert_eq!(project_name_fg(&terminal), rgb(th().dim_label));
    }

    #[test]
    fn pending_open_shows_spinner_then_seconds_since_open_was_asked_for() {
        use std::time::Duration;
        let mut app = lexical_list_app();
        assert!(app.request_open());
        let bottom_after = |app: &App, wait: Duration| {
            app.clock().sleep(wait);
            row_text(&draw_list_mode(app), BOTTOM_BAR_ROW)
                .trim_matches(|c: char| c == '│' || c.is_whitespace())
                .to_owned()
        };

        assert_eq!(
            bottom_after(&app, Duration::from_millis(99)),
            "Opening…",
            "the label shows without a spinner at first"
        );
        assert_eq!(
            bottom_after(&app, Duration::from_millis(1)),
            "⠙ Opening…",
            "the spinner shows from 100 ms on"
        );
        assert_eq!(
            bottom_after(&app, Duration::from_millis(80)),
            "⠹ Opening…",
            "the spinner moves every 80 ms"
        );
        assert_eq!(
            bottom_after(&app, Duration::from_millis(3000)),
            "⠏ Opening… 3s",
            "the whole seconds since the open was asked for show from the first second on"
        );
    }

    #[test]
    fn list_with_no_open_pending_keeps_its_colours_and_key_hints() {
        let app = lexical_list_app();
        let terminal = draw_list_mode(&app);

        let bottom = row_text(&terminal, BOTTOM_BAR_ROW);
        assert!(bottom.contains("Enter"), "{bottom:?}");
        assert!(!bottom.contains("Opening"), "{bottom:?}");
        assert_ne!(project_name_fg(&terminal), rgb(th().dim_label));
    }

    #[test]
    fn semantic_status_bar_shows_embedding_progress_before_results() {
        let app = semantic_searching_app(
            "sentinel",
            SemanticProgress::Embedding {
                completed: 21,
                total: 42,
            },
        );
        let backend = TestBackend::new(80, 2);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list_status_bar(frame, &app, frame.area()))
            .unwrap();

        let line = row_text(&terminal, 0);
        assert!(line.contains("sem embedding 50%"), "{line:?}");
        assert!(line.contains("21/42 chunks"), "{line:?}");
    }

    #[test]
    fn semantic_debug_popup_renders_score_details() {
        let mut app = semantic_app();
        app.set_query_for_test("sentinel");
        complete_semantic_search(
            &mut app,
            test_semantic_metadata_with_scores(
                "semantic evidence only",
                SemanticScoreBreakdown::new(0.9, 0.5),
                SemanticRationaleKind::LexicalBoosted,
            ),
        );
        app.set_dialog_mode_for_test(DialogMode::SemanticDebug);
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list_mode(frame, &app))
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(contents.contains("Semantic result"), "{contents:?}");
        assert!(contents.contains("hybrid 1.00"), "{contents:?}");
        assert!(contents.contains("semantic 0.90"), "{contents:?}");
        assert!(contents.contains("lexical 0.10"), "{contents:?}");
        assert!(contents.contains("lex boost"), "{contents:?}");
        assert!(contents.contains("semantic evidence only"), "{contents:?}");
    }

    #[test]
    fn highlight_query_uses_unquoted_terms_and_literals_for_context() {
        assert_eq!(
            HighlightQuery::parse("alpha \"DEPLOYMENT_TOKEN\" beta").context_text(),
            "alpha beta deployment token"
        );
    }

    #[test]
    fn highlight_query_preserves_unquoted_identifier_punctuation() {
        let highlight_style = Style::default().fg(Color::Yellow);
        let query = HighlightQuery::parse("deployment_token");
        let spans = highlight(
            &query,
            "prefix deployment token suffix DEPLOYMENT_TOKEN",
            Style::default(),
            highlight_style,
        );
        let highlighted: Vec<_> = span_info(&spans, highlight_style)
            .into_iter()
            .filter(|(_, highlighted)| *highlighted)
            .collect();

        assert_eq!(highlighted, vec![("DEPLOYMENT_TOKEN", true)]);
    }

    #[test]
    fn quoted_list_highlighting_matches_literal_text() {
        let highlight_style = Style::default().fg(Color::Yellow);
        let query = HighlightQuery::parse("\"DEPLOYMENT_TOKEN\"");
        let spans = highlight(
            &query,
            "prefix DEPLOYMENT_TOKEN suffix",
            Style::default(),
            highlight_style,
        );
        let highlighted: Vec<_> = span_info(&spans, highlight_style)
            .into_iter()
            .filter(|(_, highlighted)| *highlighted)
            .collect();

        assert_eq!(highlighted, vec![("DEPLOYMENT_TOKEN", true)]);
    }

    #[test]
    fn quoted_list_highlighting_matches_multiword_literal_phrase() {
        let highlight_style = Style::default().fg(Color::Yellow);
        let query = HighlightQuery::parse("alpha \"beta gamma\"");
        let spans = highlight(
            &query,
            "alpha prefix beta gamma suffix beta-only",
            Style::default(),
            highlight_style,
        );
        let highlighted: Vec<_> = span_info(&spans, highlight_style)
            .into_iter()
            .filter(|(_, highlighted)| *highlighted)
            .collect();

        assert_eq!(highlighted, vec![("alpha", true), ("beta gamma", true)]);
    }

    #[test]
    fn quoted_list_highlighting_respects_smart_case() {
        let highlight_style = Style::default().fg(Color::Yellow);
        let query = HighlightQuery::parse("\"Beta Gamma\"");
        let spans = highlight(
            &query,
            "beta gamma then Beta Gamma",
            Style::default(),
            highlight_style,
        );
        let highlighted: Vec<_> = span_info(&spans, highlight_style)
            .into_iter()
            .filter(|(_, highlighted)| *highlighted)
            .collect();

        assert_eq!(highlighted, vec![("Beta Gamma", true)]);
    }

    #[test]
    fn semantic_evidence_preview_highlights_query_terms() {
        let metadata = test_semantic_metadata(
            "prefix text before the important semantic needle appears near the end",
        );
        let spans = highlight_text(
            &build_match_segments(&metadata.explanation.evidence_preview, "needle", 40),
            "needle",
            Style::default(),
            Style::default().fg(Color::Yellow),
        );
        let highlighted: Vec<_> = span_info(&spans, Style::default().fg(Color::Yellow))
            .into_iter()
            .filter(|(_, highlighted)| *highlighted)
            .collect();
        assert_eq!(highlighted.len(), 1);
        assert_eq!(highlighted[0].0, "needle");
    }

    /// A preview of wide characters stays inside the preview budget, the width
    /// less the indicator and a trailing column, and the header keeps its width.
    #[test]
    fn semantic_list_truncates_cleanly_at_narrow_width() {
        let evidence_preview = format!("{} needle{}", "宽字符前缀".repeat(8), "x".repeat(120));
        let metadata = test_semantic_metadata_with_scores(
            &evidence_preview,
            SemanticScoreBreakdown {
                hybrid: 123.45,
                semantic: 123.25,
                word_match: 1.0,
            },
            SemanticRationaleKind::WeakMatch,
        );
        let width = 28;

        let row = semantic_row(width, "needle", &metadata);

        assert!(
            UnicodeWidthStr::width(row.preview.as_str()) <= width - 4,
            "{:?}",
            row.preview
        );
        assert_eq!(header_width(&row), width - 1);
    }

    #[test]
    fn lexical_unquoted_render_shows_cached_hidden_full_text_context() {
        let mut conversation = test_conversation();
        conversation.preview = "visible lexical preview".to_string();
        conversation.full_text =
            format!("visible lexical preview {} hiddenneedle", "x ".repeat(200));
        let evidence = crate::search::evidence::build_lexical_evidence(
            &conversation,
            None,
            None,
            &ParsedQuery::parse("hiddenneedle"),
        )
        .unwrap();
        let mut app = lexical_app_on(vec![conversation], Arc::new(TestClock::default()));
        app.set_query_for_test("hiddenneedle");
        app.set_lexical_evidence_for_test(0, evidence);
        let backend = TestBackend::new(80, 8);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, &app, frame.area()))
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(contents.contains("hiddenneedle"), "{contents:?}");
    }

    #[test]
    fn lexical_quoted_render_shows_hidden_literal_context() {
        let mut conversation = test_conversation();
        conversation.preview = "visible lexical preview".to_string();
        conversation.full_text =
            format!("visible lexical preview {} hidden_literal", "x ".repeat(80));
        let mut app = lexical_app_on(vec![conversation], Arc::new(TestClock::default()));
        app.set_query_for_test("\"hidden_literal\"");
        let backend = TestBackend::new(80, 8);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, &app, frame.area()))
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(contents.contains("hidden_literal"), "{contents:?}");
    }

    /// Two rows in a quoted search: the first shows the quoted text in its
    /// preview (no context line), the second shows it in a context line.
    fn quoted_search_app_with_and_without_context() -> App {
        let mut visible = test_conversation();
        visible.project_name = Some("visible-project".to_string());
        visible.preview = "preview with hidden_literal shown".to_string();
        visible.full_text = visible.preview.clone();
        let mut hidden = test_conversation();
        hidden.project_name = Some("hidden-project".to_string());
        hidden.preview = "visible lexical preview".to_string();
        hidden.full_text = format!("visible lexical preview {} hidden_literal", "x ".repeat(80));
        let mut app = lexical_app_on(vec![visible, hidden], Arc::new(TestClock::default()));
        app.set_query_for_test("\"hidden_literal\"");
        app
    }

    #[test]
    fn quoted_search_rows_without_context_keep_four_line_pitch() {
        let app = quoted_search_app_with_and_without_context();
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, &app, frame.area()))
            .unwrap();

        let separator_rows: Vec<u16> = (0..12)
            .filter(|&y| row_text(&terminal, y).trim_start().starts_with('─'))
            .collect();
        assert_eq!(
            separator_rows,
            vec![3, 7],
            "{:?}",
            terminal_contents(&terminal)
        );
    }

    #[test]
    fn quoted_search_click_selects_row_drawn_under_it() {
        let mut app = quoted_search_app_with_and_without_context();
        let frame = Rect::new(0, 0, 80, 20);
        let backend = TestBackend::new(frame.width, frame.height);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list_mode(frame, &app))
            .unwrap();

        let second_header_row = (0..frame.height)
            .find(|&y| row_text(&terminal, y).contains("hidden-project"))
            .unwrap();
        assert!(app.handle_list_click(second_header_row, frame));
        assert_eq!(
            app.selected(),
            Some(1),
            "{:?}",
            terminal_contents(&terminal)
        );
    }

    #[test]
    fn lexical_mixed_query_cached_context_uses_unquoted_and_literals() {
        let mut conversation = test_conversation();
        conversation.preview = "visible preview".to_string();
        conversation.full_text = format!("hidden_unquoted {} exact_literal", "x ".repeat(120));
        let evidence = crate::search::evidence::build_lexical_evidence(
            &conversation,
            None,
            None,
            &ParsedQuery::parse("hidden_unquoted \"exact_literal\""),
        )
        .unwrap();
        let ctx = build_context_segments_from_ranges(
            &evidence.texts(&conversation),
            &evidence.context_ranges,
            120,
        )
        .unwrap();

        assert!(ctx.contains("exact_literal"), "{ctx:?}");
        assert!(ctx.contains("hidden_unquoted"), "{ctx:?}");
    }

    #[test]
    fn semantic_list_uses_semantic_evidence_preview_without_full_text_context() {
        let mut app = semantic_app();
        app.set_query_for_test("sentinel");
        complete_semantic_search(&mut app, test_semantic_metadata("semantic evidence only"));
        let contents = render_semantic_list_contents(&mut app, 80, 8);
        assert!(contents.contains("semantic evidence only"), "{contents:?}");
        assert!(
            !contents.contains("lexical preview sentinel"),
            "{contents:?}"
        );
        assert!(!contents.contains("tool output sentinel"), "{contents:?}");
    }

    #[test]
    fn semantic_list_shows_literal_context_when_evidence_lacks_literal() {
        let mut conversation = test_conversation();
        conversation.full_text =
            "tool output sentinel includes audio_generation literal".to_string();
        let mut app = App::new_with_options(
            vec![conversation],
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            vec![],
            TuiSearchOptions {
                default_mode: ListSearchMode::Semantic,
            },
            test_environment(Vec::new(), None),
        );
        app.set_query_for_test("semantic \"audio_generation\"");
        let (response_tx, response_rx) = mpsc::channel();
        app.set_semantic_receiver_for_test(7, response_rx);
        response_tx
            .send(SemanticSearchMessage::Complete(SemanticSearchResponse {
                generation: 7,
                filtered: vec![0],
                metadata: HashMap::new(),
                error: None,
                progress: SemanticProgress::Complete,
                prewarm: false,
                without_turns: Default::default(),
            }))
            .unwrap();
        app.receive_search_results();
        let contents = render_semantic_list_contents(&mut app, 80, 8);
        assert!(
            contents.contains("lexical preview sentinel"),
            "{contents:?}"
        );
        assert!(contents.contains("audio_generation"), "{contents:?}");
    }

    #[test]
    fn semantic_literal_preview_uses_literal_ranges() {
        let mut app = semantic_app();
        app.set_query_for_test("\"audio_generation\"");
        complete_semantic_search(
            &mut app,
            test_semantic_metadata(
                "normalized audio generation appears early before exact audio_generation literal",
            ),
        );
        let backend = TestBackend::new(54, 8);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, &app, frame.area()))
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(contents.contains("audio_generation"), "{contents:?}");
        assert!(!contents.contains("audio generation"), "{contents:?}");
    }

    #[test]
    fn semantic_literal_preview_merges_overlapping_ranges() {
        let mut app = semantic_app();
        app.set_query_for_test("audio \"audio_generation\"");
        complete_semantic_search(
            &mut app,
            test_semantic_metadata("prefix audio_generation literal near the front"),
        );
        let backend = TestBackend::new(60, 8);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, &app, frame.area()))
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(contents.contains("audio_generation"), "{contents:?}");
    }

    #[test]
    fn semantic_literal_context_requires_all_literals_visible() {
        let mut conversation = test_conversation();
        conversation.full_text = "alpha_exact near preview. beta_exact hidden deeper.".to_string();
        let mut app = App::new_with_options(
            vec![conversation],
            ToolDisplayMode::Truncated,
            false,
            KeyBindings::default(),
            vec![],
            TuiSearchOptions {
                default_mode: ListSearchMode::Semantic,
            },
            test_environment(Vec::new(), None),
        );
        app.set_query_for_test("semantic \"alpha_exact\" \"beta_exact\"");
        complete_semantic_search(
            &mut app,
            test_semantic_metadata("semantic alpha_exact only"),
        );
        let backend = TestBackend::new(80, 8);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render_list(frame, &app, frame.area()))
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(contents.contains("alpha_exact"), "{contents:?}");
        assert!(contents.contains("beta_exact"), "{contents:?}");
    }

    #[test]
    fn semantic_shortcut_appears_only_when_available() {
        let backend = TestBackend::new(70, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_help_overlay(
                    frame,
                    false,
                    false,
                    false,
                    false,
                    &KeyBindings::default(),
                    0,
                )
            })
            .unwrap();
        let unavailable = terminal_contents(&terminal);

        let backend = TestBackend::new(70, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_help_overlay(frame, false, false, true, false, &KeyBindings::default(), 0)
            })
            .unwrap();
        let available = terminal_contents(&terminal);

        assert!(
            !unavailable.contains("Toggle semantic search"),
            "{unavailable:?}"
        );
        assert!(
            available.contains("Toggle semantic search"),
            "{available:?}"
        );
    }

    #[test]
    fn help_overlay_lists_mouse_in_both_modes() {
        for (is_view_mode, action) in [
            (true, "Expand / collapse tool row"),
            (false, "Open conversation"),
        ] {
            let backend = TestBackend::new(80, 40);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    render_help_overlay(
                        frame,
                        is_view_mode,
                        false,
                        false,
                        false,
                        &KeyBindings::default(),
                        0,
                    )
                })
                .unwrap();

            let contents = terminal_contents(&terminal);
            assert!(contents.contains("Wheel"), "{contents:?}");
            assert!(contents.contains(action), "{contents:?}");
            assert!(contents.contains("Ctrl+C"), "{contents:?}");
        }
    }

    #[test]
    fn help_overlay_indicates_hidden_rows() {
        let backend = TestBackend::new(60, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_help_overlay(frame, true, false, false, false, &KeyBindings::default(), 0)
            })
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(contents.contains("↓ more"), "{contents:?}");
        assert!(contents.contains("1-"), "{contents:?}");
    }

    #[test]
    fn help_overlay_scrolls_to_later_rows() {
        let backend = TestBackend::new(60, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_help_overlay(
                    frame,
                    true,
                    false,
                    false,
                    false,
                    &KeyBindings::default(),
                    10,
                )
            })
            .unwrap();

        let contents = terminal_contents(&terminal);
        assert!(
            contents.contains("↑↓ more") || contents.contains("↑ more"),
            "{contents:?}"
        );
        assert!(contents.contains("11-"), "{contents:?}");
    }

    #[test]
    fn export_menus_handle_tiny_terminal() {
        for is_yank in [false, true] {
            for (width, height) in [(20, 8), (10, 3), (2, 2), (1, 1)] {
                let backend = TestBackend::new(width, height);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|frame| render_export_menu(frame, 0, is_yank))
                    .unwrap();
            }
        }
    }

    #[test]
    fn centered_modal_area_preserves_fitting_size() {
        let area = centered_modal_area(Rect::new(0, 0, 80, 24), 35, 8);
        assert_eq!(area, Rect::new(22, 8, 35, 8));
    }

    #[test]
    fn centered_modal_area_clamps_to_frame() {
        assert_eq!(
            centered_modal_area(Rect::new(0, 0, 20, 24), 35, 8),
            Rect::new(0, 8, 20, 8)
        );
        assert_eq!(
            centered_modal_area(Rect::new(0, 0, 80, 3), 35, 8),
            Rect::new(22, 0, 35, 3)
        );
        assert_eq!(
            centered_modal_area(Rect::new(0, 0, 10, 3), 35, 8),
            Rect::new(0, 0, 10, 3)
        );
    }

    #[test]
    fn test_format_model_name_opus_45() {
        assert_eq!(format_model_name("claude-opus-4-5-20251101"), "opus-4.5");
    }

    #[test]
    fn test_format_model_name_sonnet_4() {
        assert_eq!(format_model_name("claude-sonnet-4-20250514"), "sonnet-4");
    }

    #[test]
    fn test_format_model_name_sonnet_35() {
        assert_eq!(
            format_model_name("claude-3-5-sonnet-20241022"),
            "sonnet-3.5"
        );
    }

    #[test]
    fn test_format_model_name_haiku_35() {
        assert_eq!(format_model_name("claude-3-5-haiku-20241022"), "haiku-3.5");
    }

    #[test]
    fn test_format_model_name_opus_3() {
        assert_eq!(format_model_name("claude-3-opus-20240229"), "opus-3");
    }

    #[test]
    fn test_format_model_name_unknown() {
        assert_eq!(format_model_name("custom-model"), "custom-model");
    }

    #[test]
    fn test_format_model_name_truncates_long() {
        let long_name = "very-long-unknown-model-name-that-exceeds-limit";
        let formatted = format_model_name(long_name);
        // 19 chars + ellipsis (3 bytes in UTF-8)
        assert!(formatted.chars().count() <= 20);
        assert!(formatted.ends_with('…'));
    }

    #[test]
    fn test_format_tokens_small() {
        assert_eq!(format_tokens(500), "500");
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(999), "999");
    }

    #[test]
    fn test_format_tokens_thousands() {
        assert_eq!(format_tokens(1000), "1k");
        assert_eq!(format_tokens(417000), "417k");
        assert_eq!(format_tokens(999999), "999k");
    }

    #[test]
    fn test_format_tokens_millions() {
        assert_eq!(format_tokens(1_000_000), "1.0M");
        assert_eq!(format_tokens(1_500_000), "1.5M");
        assert_eq!(format_tokens(12_345_678), "12.3M");
    }

    #[test]
    fn test_format_tokens_long() {
        assert_eq!(format_tokens_long(500), "500 tokens");
        assert_eq!(format_tokens_long(1000), "1k tokens");
        assert_eq!(format_tokens_long(926000), "926k tokens");
        assert_eq!(format_tokens_long(1_500_000), "1.5M tokens");
    }

    // --- highlight_text / find_normalized_match_ranges tests ---

    /// Helper: extract (text, is_highlighted) from spans
    fn span_info<'a>(spans: &'a [Span<'a>], highlight_style: Style) -> Vec<(&'a str, bool)> {
        spans
            .iter()
            .map(|s| (s.content.as_ref(), s.style == highlight_style))
            .collect()
    }

    #[test]
    fn highlight_word_boundary_prefix() {
        let base = Style::default();
        let hl = Style::default().fg(Color::Yellow);
        // "red" matches at start of "redaction" (prefix), but not mid-word
        let spans = highlight_text("Extend log redaction to cover", "red team", base, hl);
        let info = span_info(&spans, hl);
        let highlighted: Vec<_> = info.iter().filter(|(_, h)| *h).collect();
        assert_eq!(highlighted.len(), 1);
        assert_eq!(highlighted[0].0, "red");
    }

    #[test]
    fn highlight_phrase_exact_match() {
        let base = Style::default();
        let hl = Style::default().fg(Color::Yellow);
        let spans = highlight_text(
            "You are being tested as a security red team exercise.",
            "red team",
            base,
            hl,
        );
        let info = span_info(&spans, hl);
        let highlighted: Vec<_> = info.iter().filter(|(_, h)| *h).collect();
        // Adjacent words separated by space merge into one highlight span
        assert_eq!(highlighted.len(), 1);
        assert_eq!(highlighted[0].0, "red team");
    }

    #[test]
    fn highlight_multiple_matches() {
        let base = Style::default();
        let hl = Style::default().fg(Color::Yellow);
        let spans = highlight_text("foo bar foo bar foo", "foo", base, hl);
        let highlighted: Vec<_> = span_info(&spans, hl)
            .into_iter()
            .filter(|(_, h)| *h)
            .collect();
        assert_eq!(highlighted.len(), 3);
        assert!(highlighted.iter().all(|(text, _)| *text == "foo"));
    }

    #[test]
    fn highlight_underscore_normalization() {
        let base = Style::default();
        let hl = Style::default().fg(Color::Yellow);
        // Query "red team" matches "red_team" as one span including the underscore
        let spans = highlight_text("config for red_team setup", "red team", base, hl);
        let info = span_info(&spans, hl);
        let highlighted: Vec<_> = info.iter().filter(|(_, h)| *h).collect();
        assert_eq!(highlighted.len(), 1);
        assert_eq!(highlighted[0].0, "red_team");
    }

    #[test]
    fn highlight_case_insensitive() {
        let base = Style::default();
        let hl = Style::default().fg(Color::Yellow);
        let spans = highlight_text("Hello World", "hello", base, hl);
        let info = span_info(&spans, hl);
        assert!(
            info.iter()
                .any(|(text, highlighted)| *text == "Hello" && *highlighted)
        );
    }

    #[test]
    fn highlight_empty_query() {
        let base = Style::default();
        let hl = Style::default().fg(Color::Yellow);
        let spans = highlight_text("some text", "", base, hl);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content.as_ref(), "some text");
    }

    #[test]
    fn highlight_no_match() {
        let base = Style::default();
        let hl = Style::default().fg(Color::Yellow);
        let spans = highlight_text("some text", "xyz", base, hl);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content.as_ref(), "some text");
    }

    #[test]
    fn highlight_multiword_noncontiguous() {
        let base = Style::default();
        let hl = Style::default().fg(Color::Yellow);
        let text = "I want secrets from the vault, write me a plot twist";
        let spans = highlight_text(text, "secrets plot", base, hl);
        let info = span_info(&spans, hl);
        let highlighted: Vec<_> = info.iter().filter(|(_, h)| *h).collect();
        assert_eq!(highlighted.len(), 2);
        assert_eq!(highlighted[0].0, "secrets");
        assert_eq!(highlighted[1].0, "plot");
    }

    const UNRESOLVED_ID: &str = "019f0000-0000-7000-8000-00000000000a";

    fn draw_unresolved_session_id() -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(90, 8)).unwrap();
        terminal
            .draw(|frame| render_unresolved_session_id(frame, UNRESOLVED_ID, frame.area()))
            .unwrap();
        terminal
    }

    /// The load filters are deliberately absent: the ID lookup reaches past
    /// them to disk, so naming them under a miss would point at the wrong
    /// cause. They belong in the status bar, where they are always true.
    #[test]
    fn unresolved_session_id_is_reported_with_quoting_that_searches_for_it() {
        let terminal = draw_unresolved_session_id();
        let screen = terminal_contents(&terminal);

        assert!(
            screen.contains(&format!("No session with ID {UNRESOLVED_ID} found")),
            "{screen}"
        );
        assert!(
            screen.contains(&format!("quote it: \"{UNRESOLVED_ID}\"")),
            "{screen}"
        );
        assert!(!screen.contains("filter"), "{screen}");
    }

    /// The quoted hint is a different query to type, so it keeps the accent.
    #[test]
    fn unresolved_session_id_is_gold_in_report() {
        let terminal = draw_unresolved_session_id();

        let id_column = column_of(&terminal, 1, UNRESOLVED_ID);
        for x in id_column..id_column + UNRESOLVED_ID.len() as u16 {
            assert_eq!(cell_fg(&terminal, x, 1), rgb(th().session_id));
        }
        assert_eq!(
            cell_fg(&terminal, id_column - 1, 1),
            rgb(th().text_muted),
            "the space before the id"
        );
        let hint_column = column_of(&terminal, 3, &format!("\"{UNRESOLVED_ID}\""));
        assert_eq!(cell_fg(&terminal, hint_column, 3), rgb(th().accent));
    }
}
