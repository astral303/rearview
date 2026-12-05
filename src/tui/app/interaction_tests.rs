use super::availability::Wait;
use super::claude_home::{ClaudeHome, app_reading};
use super::refresh_tests::{
    listed_names, selected_name, serve_list_change, serve_session_refresh, status_text,
};
use super::semantic_test_helpers::*;
use super::test_waits::{finish_view_render, finish_view_search};
use super::*;
use crate::config::KeyBinding;
use crate::history::environment::test_support::{cache_rows, test_environment};
use crate::tui::actions_menu::SessionAction;
use chrono::TimeZone;
use std::cell::RefCell;

/// The session ID `tests/fixtures/codex/rollout.jsonl` states in its header.
const CODEX_SESSION_ID: &str = "019f0000-0000-7000-8000-00000000000a";

fn test_conversation(path: PathBuf, custom_title: Option<String>) -> Conversation {
    let mut full_text = "hello body".to_string();
    if let Some(title) = &custom_title {
        full_text = format!("{} {}", title, full_text);
    }
    Conversation {
        source: crate::history::Source::Claude,
        subagents: Vec::new(),
        session_id: path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned(),
        path,
        index: 0,
        timestamp: Local.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        preview: "hello body".to_string(),
        preview_first: "hello body".to_string(),
        preview_last: "hello body".to_string(),
        search_text_lower: search::normalize_for_search(&full_text),
        semantic_turns: vec!["hello body".to_string()],
        semantic_turn_ranges: vec![crate::agent::refs::MessageRange::single(1)],
        full_text,
        agent_search_text: String::new(),
        thinking_and_tool_call_text: String::new(),
        project_name: Some("project".to_string()),
        project_path: None,
        cwd: None,
        message_count: 1,
        message_times: crate::history::MessageTimes::default(),
        message_text_starts: crate::history::MessageTextStarts::default(),
        assistant_messages: 1,
        parse_errors: Vec::new(),
        summary: None,
        custom_title,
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

/// An app listing the session at `path`, one of `home`'s, and reading
/// sessions again through `home`, whose sessions a load cached first.
fn app_with_conversation(home: &ClaudeHome, path: PathBuf, custom_title: Option<String>) -> App {
    let environment = home.environment();
    let listed = home.rows(&environment);
    let mut row = test_conversation(path, custom_title);
    row.cache_address = listed
        .into_iter()
        .find(|listed| listed.path == row.path)
        .and_then(|listed| listed.cache_address);
    app_reading(vec![row], environment)
}

fn write_conversation(path: &std::path::Path, title: Option<&str>) {
    let mut lines = vec![r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"hello body"}}"#.to_string()];
    if let Some(title) = title {
        lines.push(format!(
            r#"{{"type":"custom-title","customTitle":"{}","sessionId":"abc123"}}"#,
            title
        ));
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

pub(super) fn write_named_conversation(path: &std::path::Path, text: &str) {
    let line = serde_json::json!({
        "type": "user",
        "timestamp": "2024-01-01T00:00:00Z",
        "message": {"role": "user", "content": text}
    })
    .to_string();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("{line}\n")).unwrap();
}

/// The user's prompt before the agent's calls. The list lists a session
/// holding it, and a load caches that session.
const OPENING_PROMPT: &str = r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"run it"}}"#;

/// The opening prompt, then one assistant message of a call whose input is
/// long enough to be truncated.
pub(super) fn write_tool_conversation(path: &std::path::Path) {
    let line = r#"{"type":"assistant","timestamp":"2024-01-01T00:00:00Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"one\ntwo\nthree\nfour\nfive\nsix"}}]}}"#;
    std::fs::write(path, format!("{OPENING_PROMPT}\n{line}\n")).unwrap();
}

/// The opening prompt, then one assistant message of two calls, each with an
/// input long enough to be truncated.
fn write_two_truncated_calls_conversation(path: &std::path::Path) {
    let line = r#"{"type":"assistant","timestamp":"2024-01-01T00:00:00Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"one\ntwo\nthree\nfour\nfive\nmore"}},{"type":"tool_use","id":"toolu_2","name":"Bash","input":{"command":"six\nseven\neight\nnine\nten\nmore"}}]}}"#;
    std::fs::write(path, format!("{OPENING_PROMPT}\n{line}\n")).unwrap();
}

/// The opening prompt, then one assistant message of a call whose input fits
/// under the line limit.
fn write_short_tool_conversation(path: &std::path::Path) {
    let line = r#"{"type":"assistant","timestamp":"2024-01-01T00:00:00Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}"#;
    std::fs::write(path, format!("{OPENING_PROMPT}\n{line}\n")).unwrap();
}

/// A user message, a run of three calls, and a closing user message. The
/// first call's input and the third call's result are long enough to be
/// truncated; the second call has nothing to expand.
fn write_tool_run_conversation(path: &std::path::Path) {
    let lines = [
        r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"intro"}}"#,
        r#"{"type":"assistant","timestamp":"2024-01-01T00:00:01Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"one\ntwo\nthree\nfour\nfive\nsix"}}]}}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#,
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_2","name":"Read","input":{"file_path":"src/lib.rs"}}]}}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_2","content":"short"}]}}"#,
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_3","name":"Bash","input":{"command":"ls"}}]}}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_3","content":"r1\nr2\nr3\nr4\nr5\nr6"}]}}"#,
        r#"{"type":"user","timestamp":"2024-01-01T00:00:02Z","message":{"role":"user","content":"outro"}}"#,
    ];
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// Eight one-row messages, each on an even row with a blank row between, so a
/// five-row viewport holds three of them.
fn write_short_message_conversation(path: &std::path::Path) {
    let lines: Vec<String> = (0..8)
        .map(|index| {
            serde_json::json!({
                "type": "user",
                "timestamp": "2024-01-01T00:00:00Z",
                "message": {"role": "user", "content": format!("message {index}")}
            })
            .to_string()
        })
        .collect();
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

fn app_with_short_messages(dir: &tempfile::TempDir) -> App {
    let path = dir.path().join("short.jsonl");
    write_short_message_conversation(&path);
    app_with_tool_conversation(path, ToolDisplayMode::Hidden)
}

fn app_with_focused_tool_run(dir: &tempfile::TempDir) -> App {
    let path = dir.path().join("run.jsonl");
    write_tool_run_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(focused_message(&app), Some(1));
    app
}

/// A user message, one call whose input and result are both long enough to
/// be truncated, and a closing user message.
fn write_doubly_truncated_call_conversation(path: &std::path::Path) {
    let lines = [
        r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"intro"}}"#,
        r#"{"type":"assistant","timestamp":"2024-01-01T00:00:01Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"one\ntwo\nthree\nfour\nfive\nsix"}}]}}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"r1\nr2\nr3\nr4\nr5\nr6"}]}}"#,
        r#"{"type":"user","timestamp":"2024-01-01T00:00:02Z","message":{"role":"user","content":"outro"}}"#,
    ];
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// The run of `write_doubly_truncated_call_conversation` expanded, with its
/// one call focused and both of its bodies still truncated.
fn app_with_focused_doubly_truncated_call(dir: &tempfile::TempDir) -> App {
    let path = dir.path().join("run.jsonl");
    write_doubly_truncated_call_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Right);
    assert_eq!(stop(&app), (Some(1), Some(0)));
    assert_eq!(expanded_tool_count(&app), 1);
    assert!(!view_text(&app).contains("five"));
    assert!(!view_text(&app).contains("r6"));
    app
}

fn focused_message(app: &App) -> Option<usize> {
    if let AppMode::View(state) = app.app_mode() {
        state.focused_message()
    } else {
        unreachable!()
    }
}

fn focused_call(app: &App) -> Option<usize> {
    if let AppMode::View(state) = app.app_mode() {
        state.focused_call()
    } else {
        unreachable!()
    }
}

/// The focus as `]` and `[` see it: which message, and which of its calls.
fn stop(app: &App) -> (Option<usize>, Option<usize>) {
    (focused_message(app), focused_call(app))
}

fn scroll_offset(app: &App) -> usize {
    if let AppMode::View(state) = app.app_mode() {
        state.scroll_offset
    } else {
        unreachable!()
    }
}

fn message_start(app: &App, message: usize) -> usize {
    if let AppMode::View(state) = app.app_mode() {
        state.message_ranges[message].start_line
    } else {
        unreachable!()
    }
}

fn call_start(app: &App, call: usize) -> usize {
    if let AppMode::View(state) = app.app_mode() {
        state.call_ranges[call].input.start_line
    } else {
        unreachable!()
    }
}

/// Scroll to `row` one press at a time, so the focus sync runs for every row.
/// A press that does not move the offset fails instead of looping forever.
fn scroll_to(app: &mut App, row: usize, viewport_height: usize) {
    loop {
        let before = scroll_offset(app);
        let code = match before.cmp(&row) {
            std::cmp::Ordering::Equal => return,
            std::cmp::Ordering::Less => KeyCode::Down,
            std::cmp::Ordering::Greater => KeyCode::Up,
        };
        app.handle_key(code, KeyModifiers::empty(), viewport_height);
        assert_ne!(scroll_offset(app), before, "cannot scroll to row {row}");
    }
}

pub(super) fn app_with_tool_conversation(path: PathBuf, tool_display: ToolDisplayMode) -> App {
    let mut app = app_over_cached_sessions(vec![test_conversation(path, None)], tool_display);
    app.selected = Some(0);
    app.enter_view_mode(80);
    app
}

/// An app listing `rows`, showing tools as `tool_display`, over the test's
/// own session cache.
fn app_listing(rows: Vec<Conversation>, tool_display: ToolDisplayMode) -> App {
    App::new_with_options(
        rows,
        tool_display,
        false,
        KeyBindings::default(),
        Vec::new(),
        TuiSearchOptions::default(),
        test_environment(Vec::new(), None),
    )
}

/// [`app_listing`], with each row's session cached first by a load, as the
/// viewer reads it.
fn app_over_cached_sessions(mut rows: Vec<Conversation>, tool_display: ToolDisplayMode) -> App {
    cache_rows(&mut rows);
    app_listing(rows, tool_display)
}

/// A Codex rollout, whose file name puts a timestamp before the session ID.
fn write_codex_rollout(directory: &std::path::Path) -> PathBuf {
    let path = directory.join(format!(
        "rollout-2026-02-04T12-30-00-{CODEX_SESSION_ID}.jsonl"
    ));
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex/rollout.jsonl"),
        &path,
    )
    .unwrap();
    path
}

/// `code`, then the render it requested, once its rows show.
pub(super) fn press(app: &mut App, code: KeyCode) {
    app.handle_key(code, KeyModifiers::empty(), 17);
    finish_view_render(app, 17);
}

/// A click on screen row `row`, then the render it requested.
fn click(app: &mut App, row: u16, frame: Rect) -> bool {
    let changed = app.handle_view_click(row, frame);
    finish_view_render(app, 17);
    changed
}

thread_local! {
    static COPIED_TEXT: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn record_copied_text(text: &str) -> Result<ClipboardDestination, String> {
    COPIED_TEXT.with(|copied| copied.borrow_mut().push(text.to_owned()));
    Ok(ClipboardDestination::System)
}

/// Run `action` and return what the app copied during it. Every test on this
/// thread shares the one buffer, so each read starts by clearing it.
pub(super) fn copied_during(app: &mut App, action: impl FnOnce(&mut App)) -> Vec<String> {
    COPIED_TEXT.with(|copied| copied.borrow_mut().clear());
    action(app);
    COPIED_TEXT.with(|copied| std::mem::take(&mut *copied.borrow_mut()))
}

pub(super) fn copied_by(app: &mut App, code: KeyCode) -> Vec<String> {
    copied_during(app, |app| press(app, code))
}

fn expanded_tool_count(app: &App) -> usize {
    if let AppMode::View(state) = app.app_mode() {
        state.expanded_tool_outputs.len()
    } else {
        unreachable!()
    }
}

fn tool_click_row(app: &App, frame: Rect) -> u16 {
    let rows = if let AppMode::View(state) = app.app_mode() {
        0..state.rendered_lines.len()
    } else {
        unreachable!()
    };
    click_row_in(app, frame, rows)
}

/// The screen row of the first clickable line among `rows`.
fn click_row_in(app: &App, frame: Rect, rows: std::ops::Range<usize>) -> u16 {
    if let AppMode::View(state) = app.app_mode() {
        let layout = ui::view_layout_rects(frame, app, state);
        let idx = rows
            .into_iter()
            .find(|&row| state.rendered_lines[row].clickable)
            .unwrap();
        layout.content.y + (idx - state.scroll_offset) as u16
    } else {
        unreachable!()
    }
}

fn view_text(app: &App) -> String {
    if let AppMode::View(state) = app.app_mode() {
        state
            .rendered_lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|(text, _)| text.as_str()))
            .collect()
    } else {
        unreachable!()
    }
}

fn view_expanded_tool_id(app: &App) -> ToolOutputId {
    if let AppMode::View(state) = app.app_mode() {
        assert_eq!(state.expanded_tool_outputs.len(), 1);
        state.expanded_tool_outputs.iter().next().unwrap().clone()
    } else {
        unreachable!()
    }
}

fn assert_cached_tool_output_survives_file_removal(
    app: &mut App,
    expect_hovered_tool_output_retained: bool,
) {
    let frame = Rect::new(0, 0, 120, 20);
    let row = tool_click_row(app, frame);

    assert!(click(app, row, frame));
    let expanded_id = if expect_hovered_tool_output_retained {
        Some(view_expanded_tool_id(app))
    } else {
        None
    };
    assert!(view_text(app).contains("five"));

    assert!(click(app, row, frame));
    if let AppMode::View(state) = app.app_mode() {
        assert!(state.expanded_tool_outputs.is_empty());
        if expect_hovered_tool_output_retained {
            assert_eq!(state.hovered_tool_output, expanded_id);
        }
    }
    assert!(!view_text(app).contains("five"));
}

#[test]
fn semantic_ranked_selection_opens_selected_conversation_and_returns() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.jsonl");
    let second = dir.path().join("second.jsonl");
    write_named_conversation(&first, "first body");
    write_named_conversation(&second, "second body");
    let mut rows = vec![
        test_conversation(first.clone(), None),
        test_conversation(second.clone(), None),
    ];
    cache_rows(&mut rows);
    let mut app = App::new_with_options(
        rows,
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
        test_environment(Vec::new(), None),
    );
    let (_request_tx, _request_rx, response_tx) = connect_semantic_search_channels(&mut app);
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(7);
    app.semantic_search.pending_generation = Some(7);

    send_semantic_complete_response(
        &response_tx,
        7,
        vec![1, 0],
        HashMap::from([(1, test_semantic_metadata(1, "second semantic preview"))]),
        SemanticProgress::Complete,
    );

    assert!(app.receive_search_results());
    assert_eq!(app.filtered(), &[1, 0]);
    assert_eq!(app.selected(), Some(0));
    app.enter_view_mode(80);
    assert!(matches!(app.app_mode(), AppMode::View(_)));
    if let AppMode::View(state) = app.app_mode() {
        assert_eq!(state.conversation_path, second);
    }
    assert!(view_text(&app).contains("second body"));

    app.exit_view_mode();

    assert!(matches!(app.app_mode(), AppMode::List));
    assert_eq!(app.filtered(), &[1, 0]);
    assert_eq!(app.selected(), Some(0));
}

#[test]
fn semantic_list_click_uses_three_line_rows() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.jsonl");
    let second = dir.path().join("second.jsonl");
    write_named_conversation(&first, "first body");
    write_named_conversation(&second, "second body");
    let mut app = App::new_with_options(
        vec![
            test_conversation(first, None),
            test_conversation(second, None),
        ],
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
        test_environment(Vec::new(), None),
    );
    let (_request_tx, request_rx) = mpsc::channel();
    let (response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(_request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.list_search_mode = ListSearchMode::Semantic;
    app.query = "needle".to_string();
    app.cursor_pos = app.query.chars().count();
    app.search_generation.advance_to(7);
    app.semantic_search.pending_generation = Some(7);
    drop(request_rx);
    send_semantic_complete_response(
        &response_tx,
        7,
        vec![0, 1],
        HashMap::from([
            (0, test_semantic_metadata(0, "first")),
            (1, test_semantic_metadata(1, "second")),
        ]),
        SemanticProgress::Complete,
    );
    app.receive_search_results();
    let frame = Rect::new(0, 0, 80, 20);

    assert!(app.handle_list_click(6, frame));

    assert_eq!(app.selected(), Some(1));
}

fn widest_row(app: &App) -> usize {
    let AppMode::View(state) = app.app_mode() else {
        unreachable!()
    };
    state
        .rendered_lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|(text, _)| text.chars().count())
                .sum()
        })
        .max()
        .unwrap()
}

fn row_count(app: &App) -> usize {
    let AppMode::View(state) = app.app_mode() else {
        unreachable!()
    };
    state.rendered_lines.len()
}

#[test]
fn i_rewraps_rows_beside_timestamp_column_and_back() {
    const FRAME_WIDTH: usize = 60;
    let home = ClaudeHome::new();
    let path = home.transcript("long");
    write_named_conversation(&path, &"word ".repeat(60));
    let mut app = app_with_conversation(&home, path, None);
    app.selected = Some(0);
    app.enter_view_mode(FRAME_WIDTH);
    let rows_without_timing = row_count(&app);
    assert!(rows_without_timing >= 5, "{rows_without_timing} rows");
    assert!(widest_row(&app) + crate::tui::viewer::GUTTER_WIDTH <= FRAME_WIDTH);

    press(&mut app, KeyCode::Char('i'));
    assert!(widest_row(&app) + crate::tui::viewer::GUTTER_WIDTH <= FRAME_WIDTH);
    assert!(row_count(&app) > rows_without_timing);

    press(&mut app, KeyCode::Char('i'));
    assert_eq!(row_count(&app), rows_without_timing);
}

#[test]
fn view_click_toggles_clickable_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Truncated);
    let frame = Rect::new(0, 0, 120, 20);
    let row = tool_click_row(&app, frame);

    assert!(click(&mut app, row, frame));
    let expanded_id = view_expanded_tool_id(&app);
    assert!(view_text(&app).contains("five"));

    assert!(click(&mut app, row, frame));
    if let AppMode::View(state) = app.app_mode() {
        assert!(state.expanded_tool_outputs.is_empty());
        assert_eq!(state.hovered_tool_output, Some(expanded_id));
    }
}

#[test]
fn view_click_uses_cached_entries_after_file_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path.clone(), ToolDisplayMode::Truncated);
    std::fs::remove_file(&path).unwrap();
    assert_cached_tool_output_survives_file_removal(&mut app, true);
}

#[test]
fn single_file_view_click_uses_cached_entries_after_file_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = App::new_single_file_read(
        path.clone(),
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );
    app.check_view_resize(80);
    finish_view_render(&mut app, 17);
    std::fs::remove_file(&path).unwrap();
    assert_cached_tool_output_survives_file_removal(&mut app, false);
}

#[test]
fn view_hover_tracks_clickable_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Truncated);
    let frame = Rect::new(0, 0, 120, 20);
    let (row, id) = if let AppMode::View(state) = app.app_mode() {
        let layout = ui::view_layout_rects(frame, &app, state);
        let idx = state
            .rendered_lines
            .iter()
            .position(|line| line.clickable)
            .unwrap();
        let id = state.rendered_lines[idx].tool_output_id.clone().unwrap();
        (layout.content.y + (idx - state.scroll_offset) as u16, id)
    } else {
        unreachable!()
    };

    assert!(app.handle_view_mouse_move(row, frame));
    if let AppMode::View(state) = app.app_mode() {
        assert_eq!(state.hovered_tool_output, Some(id));
    }
    assert!(app.handle_view_mouse_move(0, frame));
    if let AppMode::View(state) = app.app_mode() {
        assert_eq!(state.hovered_tool_output, None);
    }
}

#[test]
fn enter_expands_and_collapses_focused_tool_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    press(&mut app, KeyCode::Char('J'));

    press(&mut app, KeyCode::Enter);
    assert_eq!(expanded_tool_count(&app), 1);
    assert!(view_text(&app).contains("(expanded):"));
    assert!(view_text(&app).contains("one"));

    press(&mut app, KeyCode::Enter);
    assert_eq!(expanded_tool_count(&app), 0);
    assert!(!view_text(&app).contains("(expanded):"));
}

#[test]
fn enter_without_message_navigation_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);

    press(&mut app, KeyCode::Enter);

    assert_eq!(expanded_tool_count(&app), 0);
}

#[test]
fn enter_on_message_without_tool_run_does_nothing() {
    let home = ClaudeHome::new();
    let path = home.transcript("plain");
    write_conversation(&path, None);
    let mut app = app_with_conversation(&home, path, None);
    app.selected = Some(0);
    app.enter_view_mode(80);
    press(&mut app, KeyCode::Char('J'));

    press(&mut app, KeyCode::Enter);

    assert_eq!(expanded_tool_count(&app), 0);
}

#[test]
fn enter_on_row_leaves_open_pending_for_next_frame() {
    let home = ClaudeHome::new();
    let path = home.transcript("plain");
    write_conversation(&path, None);
    let mut app = app_with_conversation(&home, path, None);
    app.selected = Some(0);

    press(&mut app, KeyCode::Enter);

    assert!(matches!(app.app_mode(), AppMode::List));
    assert!(app.is_opening());
}

/// The viewer's read runs off the drawing thread: the pass that starts it
/// leaves the list opening, and a later pass shows the viewer once its rows
/// arrive.
#[test]
fn pending_open_reads_session_off_drawing_thread_then_enters_viewer() {
    let home = ClaudeHome::new();
    let path = home.transcript("plain");
    write_conversation(&path, None);
    let mut app = app_with_conversation(&home, path, None);
    app.selected = Some(0);
    press(&mut app, KeyCode::Enter);

    assert!(app.complete_pending_open(80, 17, Duration::ZERO));
    assert!(
        matches!(app.app_mode(), AppMode::List) && app.is_opening(),
        "the list shows Opening… while the read runs"
    );

    assert!(crate::tui::app::test_waits::finish_pending_open(
        &mut app, 80
    ));
    assert!(matches!(app.app_mode(), AppMode::View(_)));
    assert!(!app.is_opening());
    assert!(!app.complete_pending_open(80, 17, Duration::ZERO));
}

#[test]
fn pending_open_opens_requested_session_after_list_reorders() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.jsonl");
    let second = dir.path().join("second.jsonl");
    write_conversation(&first, None);
    write_conversation(&second, None);
    let mut app = app_over_cached_sessions(
        vec![
            test_conversation(first, None),
            test_conversation(second.clone(), None),
        ],
        ToolDisplayMode::Hidden,
    );
    let (tx, rx) = std::sync::mpsc::channel();
    app.search_rx = rx;
    app.selected = Some(1);
    press(&mut app, KeyCode::Enter);

    tx.send(SearchResponse {
        filtered: vec![0, 1],
        generation: app.search_generation(),
        mode: ListSearchMode::Lexical,
        evidence: std::collections::HashMap::new(),
        lines: ResultLines::default(),
        is_exact_literal: false,
    })
    .unwrap();
    assert!(app.receive_search_results());
    assert_eq!(app.selected(), Some(0));
    assert!(crate::tui::app::test_waits::finish_pending_open(
        &mut app, 80
    ));

    let AppMode::View(view) = app.app_mode() else {
        panic!("the pending open did not enter the viewer");
    };
    assert_eq!(view.conversation_path, second);
}

#[test]
fn row_click_requests_open() {
    let home = ClaudeHome::new();
    let path = home.transcript("plain");
    write_conversation(&path, None);
    let mut app = app_with_conversation(&home, path, None);
    let frame_area = Rect::new(0, 0, 80, 17);

    assert!(app.open_clicked_row(3, frame_area));

    assert!(app.is_opening());
}

#[test]
fn ctrl_o_on_loaded_list_selects_selected_session() {
    let path = PathBuf::from("plain.jsonl");
    let row = test_conversation(path.clone(), None);
    let mut app = app_listing(vec![row], ToolDisplayMode::Hidden);

    let action = press_with(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);

    assert!(
        matches!(action, Some(Action::Select(selected)) if selected == path),
        "Ctrl+O selects the selected session"
    );
}

fn app_loading() -> App {
    App::new_loading_with_options(
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        ListFilters::default(),
        TuiSearchOptions::default(),
        test_environment(Vec::new(), None),
    )
}

fn app_loading_with_row(path: PathBuf) -> App {
    let mut app = app_loading();
    app.append_conversations(vec![test_conversation(path, None)]);
    assert!(app.is_loading());
    app
}

/// The row of session `name`, titled with its name and active at `minute`
/// past midnight.
fn titled_row(name: &str, minute: u32) -> Conversation {
    let path = PathBuf::from(format!("{name}.jsonl"));
    let mut row = test_conversation(path, Some(name.to_owned()));
    row.timestamp = Local.with_ymd_and_hms(2024, 1, 1, 0, minute, 0).unwrap();
    row
}

/// A list loading the sessions `rows` names, in that order, each a
/// [`titled_row`].
fn app_loading_rows(rows: &[(&str, u32)]) -> App {
    let mut app = app_loading();
    app.append_conversations(
        rows.iter()
            .map(|&(name, minute)| titled_row(name, minute))
            .collect(),
    );
    assert!(app.is_loading());
    app
}

#[test]
fn enter_while_list_loads_shows_open_is_unavailable_and_doesnt_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.jsonl");
    write_conversation(&path, None);
    let mut app = app_loading_with_row(path);
    assert_eq!(app.selected(), Some(0));

    press(&mut app, KeyCode::Enter);

    assert!(!app.is_opening());
    assert_eq!(
        status_text(&app),
        Some("Open is unavailable while the list loads")
    );
}

#[test]
fn enter_without_row_while_list_loads_shows_open_is_unavailable() {
    let mut app = app_loading();
    assert_eq!(app.get_selected_path(), None);

    press(&mut app, KeyCode::Enter);

    assert_eq!(
        status_text(&app),
        Some("Open is unavailable while the list loads")
    );
}

#[test]
fn row_click_while_list_loads_shows_open_is_unavailable_as_enter_does() {
    let mut pressed = app_loading_with_row(PathBuf::from("plain.jsonl"));
    let mut clicked = app_loading_with_row(PathBuf::from("plain.jsonl"));
    let first_row = 3;

    press(&mut pressed, KeyCode::Enter);
    let is_opening = clicked.open_clicked_row(first_row, Rect::new(0, 0, 80, 17));

    assert!(!is_opening, "the click doesn't open the session");
    assert_eq!(
        status_text(&clicked),
        Some("Open is unavailable while the list loads")
    );
    assert_eq!(status_text(&clicked), status_text(&pressed));
}

/// While the launch streams the cache behind another rearview's refresh,
/// open waits until the launch has sent `Listed`, and again while another
/// rearview rebuilds the cache.
#[test]
fn open_waits_until_launch_lists_cache_and_while_another_rearview_rebuilds() {
    let mut app = app_loading_with_row(PathBuf::from("plain.jsonl"));
    app.set_cache_wait(Some(crate::history::OtherRearview::Refreshing));
    let while_streaming = app.availability(UserAction::Open);
    app.mark_launch_listed();
    let once_listed = app.availability(UserAction::Open);

    app.set_cache_wait(Some(crate::history::OtherRearview::Rebuilding));

    assert_eq!(
        while_streaming,
        ActionAvailability::Waiting(Wait::ListLoading)
    );
    assert_eq!(once_listed, ActionAvailability::Available);
    assert_eq!(
        app.availability(UserAction::Open),
        ActionAvailability::Waiting(Wait::ListLoading)
    );
}

#[test]
fn row_click_while_list_loads_selects_clicked_row() {
    let mut app = app_loading_with_row(PathBuf::from("first.jsonl"));
    app.append_conversations(vec![test_conversation(PathBuf::from("second.jsonl"), None)]);
    let second_row = 6;

    app.open_clicked_row(second_row, Rect::new(0, 0, 80, 17));

    assert_eq!(app.selected(), Some(1));
}

#[test]
fn click_below_last_shown_row_doesnt_open_next_pages_session() {
    let rows = (0..5)
        .map(|number| test_conversation(PathBuf::from(format!("{number}.jsonl")), None))
        .collect();
    let mut app = app_listing(rows, ToolDisplayMode::Hidden);
    // Four three-line rows fit; one line below them stays blank.
    let frame = Rect::new(0, 0, 80, 18);
    let blank_line = 15;

    let is_opening = app.open_clicked_row(blank_line, frame);

    assert!(!is_opening, "the click doesn't open a session");
    assert_eq!(app.selected(), Some(0), "the selection stays");
}

#[test]
fn ctrl_o_while_list_loads_selects_selected_session_and_doesnt_type() {
    let path = PathBuf::from("plain.jsonl");
    let mut app = app_loading_with_row(path.clone());

    let action = press_with(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);

    assert!(
        matches!(action, Some(Action::Select(selected)) if selected == path),
        "the key selects the selected session"
    );
    assert_eq!(app.query(), "", "the key doesn't type into the query");
    assert_eq!(status_text(&app), None);
}

#[test]
fn ctrl_x_while_list_loads_opens_actions_menu_with_resume_available() {
    let mut app = app_loading_with_row(PathBuf::from("plain.jsonl"));

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);

    assert!(app.is_actions_menu_open());
    assert!(
        app.is_action_available(SessionAction::Resume),
        "Resume runs from the menu"
    );
    assert_eq!(
        app.availability(UserAction::OnSession(SessionAction::Rename)),
        ActionAvailability::Waiting(Wait::ListLoading),
        "Rename waits for the load"
    );
    assert_eq!(
        app.availability(UserAction::OnSession(SessionAction::Delete)),
        ActionAvailability::Waiting(Wait::ListLoading),
        "Delete waits for the load"
    );
}

#[test]
fn letter_o_while_list_loads_types_into_list_query() {
    let mut app = app_loading_with_row(PathBuf::from("plain.jsonl"));

    press(&mut app, KeyCode::Char('o'));

    assert_eq!(app.query(), "o");
    assert_eq!(status_text(&app), None);
}

/// The rows of sessions `a` and `b`, both recorded in `workspace`.
fn rows_in_workspace(workspace: &std::path::Path) -> Vec<Conversation> {
    ["a", "b"]
        .into_iter()
        .map(|name| {
            let mut row = test_conversation(PathBuf::from(format!("{name}.jsonl")), None);
            row.cwd = Some(workspace.to_path_buf());
            row
        })
        .collect()
}

#[test]
fn esc_while_list_loads_after_session_id_search_shows_every_row() {
    let workspace = std::path::Path::new("/tmp/project");
    let mut app = app_loading();
    app.list_filters.workspace = Some(crate::history::workspace::tests::workspace_at_home(
        workspace,
    ));
    app.append_conversations(rows_in_workspace(workspace));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char('b'));
    // The workspace filter searches the query at once, even while the list
    // loads.
    press(&mut app, KeyCode::Tab);
    assert_eq!(
        app.filtered().len(),
        1,
        "the session ID search shows b alone"
    );

    press(&mut app, KeyCode::Esc);

    assert_eq!(app.query(), "");
    assert_eq!(app.filtered().len(), 2, "every row is shown again");
    assert_eq!(
        selected_name(&app),
        Some("b"),
        "the selection stays on b, the second row"
    );
}

#[test]
fn esc_on_loaded_list_after_session_id_search_shows_every_row() {
    let mut app = app_listing(
        rows_in_workspace(std::path::Path::new("/tmp/project")),
        ToolDisplayMode::Hidden,
    );
    press(&mut app, KeyCode::Char('b'));
    assert_eq!(
        app.filtered().len(),
        1,
        "the session ID search shows b alone"
    );

    press(&mut app, KeyCode::Esc);

    assert_eq!(app.query(), "");
    assert_eq!(app.filtered().len(), 2, "every row is shown again");
}

#[test]
fn first_row_last_row_and_half_page_down_move_selection_while_list_loads() {
    let mut app = app_loading_rows(&[
        ("a", 0),
        ("b", 1),
        ("c", 2),
        ("d", 3),
        ("e", 4),
        ("f", 5),
        ("g", 6),
        ("h", 7),
    ]);

    // `press_with` passes a ten-line viewport: half a page is five rows.
    press_with(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(
        app.selected(),
        Some(5),
        "half page down (`Ctrl+D`) moves half the viewport's lines"
    );

    press_with(&mut app, KeyCode::End, KeyModifiers::empty());
    assert_eq!(
        app.selected(),
        Some(7),
        "last row (`End`) selects the last row"
    );

    press_with(&mut app, KeyCode::Home, KeyModifiers::empty());
    assert_eq!(
        app.selected(),
        Some(0),
        "first row (`Home`) selects the first row"
    );
    assert_eq!(app.query(), "", "none of the keys types into the query");
}

/// Sessions in the order a load lists them, the newest (`d`) third. The
/// tests select the first, second and last rows; none of them is first after
/// the load's end sorts the rows.
const LOAD_ORDER: [(&str, u32); 4] = [("a", 1), ("b", 2), ("d", 4), ("c", 3)];

fn press_keys(app: &mut App, keys: &[(KeyCode, KeyModifiers)]) {
    for &(code, modifiers) in keys {
        press_with(app, code, modifiers);
    }
}

fn type_query(app: &mut App, text: &str) {
    for character in text.chars() {
        press(app, KeyCode::Char(character));
    }
}

#[test]
fn row_selected_while_list_loads_stays_selected_after_load_end() {
    const NONE: KeyModifiers = KeyModifiers::empty();
    const CONTROL: KeyModifiers = KeyModifiers::CONTROL;
    type Selection = fn(&mut App);
    let cases: [(&str, Selection, &str); 11] = [
        ("Down", |app| press_keys(app, &[(KeyCode::Down, NONE)]), "b"),
        (
            "Ctrl+N",
            |app| press_keys(app, &[(KeyCode::Char('n'), CONTROL)]),
            "b",
        ),
        (
            "Up",
            |app| {
                press_keys(
                    app,
                    &[
                        (KeyCode::Down, NONE),
                        (KeyCode::Down, NONE),
                        (KeyCode::Up, NONE),
                    ],
                )
            },
            "b",
        ),
        (
            "Ctrl+P",
            |app| {
                press_keys(
                    app,
                    &[
                        (KeyCode::Down, NONE),
                        (KeyCode::Down, NONE),
                        (KeyCode::Char('p'), CONTROL),
                    ],
                )
            },
            "b",
        ),
        (
            "PgDn",
            |app| press_keys(app, &[(KeyCode::PageDown, NONE)]),
            "c",
        ),
        (
            "PgUp",
            |app| press_keys(app, &[(KeyCode::End, NONE), (KeyCode::PageUp, NONE)]),
            "a",
        ),
        ("End", |app| press_keys(app, &[(KeyCode::End, NONE)]), "c"),
        (
            "Home",
            |app| press_keys(app, &[(KeyCode::End, NONE), (KeyCode::Home, NONE)]),
            "a",
        ),
        (
            "Ctrl+D",
            |app| press_keys(app, &[(KeyCode::Char('d'), CONTROL)]),
            "c",
        ),
        ("wheel", |app| app.scroll_mouse(1, 17), "b"),
        (
            "click",
            |app| {
                let second_row = 6;
                assert!(app.handle_list_click(second_row, Rect::new(0, 0, 80, 17)));
            },
            "b",
        ),
    ];
    for (input, select, selected) in cases {
        let mut app = app_loading_rows(&LOAD_ORDER);
        select(&mut app);
        assert_eq!(
            selected_name(&app),
            Some(selected),
            "{input} selects {selected}"
        );

        app.finish_loading();

        assert_eq!(listed_names(&app), ["d", "c", "b", "a"]);
        assert_eq!(
            selected_name(&app),
            Some(selected),
            "{selected}, selected by {input} while the list loads, stays selected after the load's end"
        );
    }
}

#[test]
fn input_leaving_selection_on_its_row_while_list_loads_doesnt_keep_it_after_load_end() {
    type Input = fn(&mut App);
    // A list of one row: its first row is its last.
    let cases: [(&str, Input); 4] = [
        ("Up", |app| press(app, KeyCode::Up)),
        ("wheel up", |app| app.scroll_mouse(-1, 17)),
        ("Down", |app| press(app, KeyCode::Down)),
        ("wheel down", |app| app.scroll_mouse(1, 17)),
    ];
    for (input, leave_selection) in cases {
        let mut app = app_loading_rows(&[("a", 1)]);
        leave_selection(&mut app);
        app.append_conversations(vec![titled_row("d", 4)]);

        app.finish_loading();

        assert_eq!(
            selected_name(&app),
            Some("d"),
            "after {input} on the only row while the list loads, the newest row is selected"
        );
    }
}

#[test]
fn click_on_selected_row_while_list_loads_keeps_it_selected_after_load_end() {
    let mut app = app_loading_rows(&LOAD_ORDER);
    assert_eq!(selected_name(&app), Some("a"));
    let first_row = 3;

    assert!(app.handle_list_click(first_row, Rect::new(0, 0, 80, 17)));
    app.finish_loading();

    assert_eq!(listed_names(&app), ["d", "c", "b", "a"]);
    assert_eq!(
        selected_name(&app),
        Some("a"),
        "the click chose a, so a stays selected after the load's end"
    );
}

#[test]
fn untouched_loading_list_selects_newest_row_after_load_end() {
    let mut app = app_loading_rows(&LOAD_ORDER);

    app.finish_loading();

    assert_eq!(selected_name(&app), Some("d"), "the newest row is selected");
}

#[test]
fn selection_matching_query_typed_while_list_loads_stays_selected_after_its_search() {
    let mut app = app_loading_rows(&[("a", 1), ("needle-b", 2), ("needle-d", 4), ("c", 3)]);
    press(&mut app, KeyCode::Down);
    type_query(&mut app, "needle");

    app.finish_loading();
    assert_eq!(
        selected_name(&app),
        Some("needle-b"),
        "the selection stays while the query's search runs"
    );
    app.settle_search_for_test();

    assert_eq!(listed_names(&app), ["needle-d", "needle-b"]);
    assert_eq!(
        selected_name(&app),
        Some("needle-b"),
        "the selection stays among the query's results"
    );
}

#[test]
fn selection_hidden_by_query_typed_while_list_loads_leaves_first_result_selected() {
    let mut app = app_loading_rows(&[("needle-a", 1), ("b", 2), ("needle-d", 4), ("c", 3)]);
    press(&mut app, KeyCode::Down);
    type_query(&mut app, "needle");

    app.finish_loading();
    app.settle_search_for_test();

    assert_eq!(listed_names(&app), ["needle-d", "needle-a"]);
    assert_eq!(
        selected_name(&app),
        Some("needle-d"),
        "the first result is selected"
    );
}

/// A list loading `rows`, each in the workspace when named in `in_workspace`,
/// with a workspace the user can turn the filter on for.
fn app_loading_rows_in_workspace(rows: &[(&str, u32)], in_workspace: &[&str]) -> App {
    let workspace = std::path::Path::new("/tmp/project");
    let mut app = app_loading();
    app.list_filters.workspace = Some(crate::history::workspace::tests::workspace_at_home(
        workspace,
    ));
    app.append_conversations(
        rows.iter()
            .map(|&(name, minute)| {
                let mut row = titled_row(name, minute);
                row.cwd = Some(if in_workspace.contains(&name) {
                    workspace.to_path_buf()
                } else {
                    PathBuf::from("/tmp/elsewhere")
                });
                row
            })
            .collect(),
    );
    app
}

#[test]
fn selection_hidden_by_workspace_filter_turned_on_while_list_loads_leaves_first_row_selected() {
    let mut app = app_loading_rows_in_workspace(&LOAD_ORDER, &["a", "d", "c"]);
    press(&mut app, KeyCode::Down);
    assert_eq!(selected_name(&app), Some("b"));

    press(&mut app, KeyCode::Tab);
    app.finish_loading();

    assert_eq!(listed_names(&app), ["d", "c", "a"]);
    assert_eq!(selected_name(&app), Some("d"), "the first row is selected");
}

#[test]
fn workspace_filter_turned_on_then_off_while_list_loads_selects_hidden_selection_again() {
    let mut app = app_loading_rows_in_workspace(&LOAD_ORDER, &["a", "d", "c"]);
    press(&mut app, KeyCode::Down);

    press(&mut app, KeyCode::Tab);
    assert_eq!(selected_name(&app), Some("a"), "b is hidden");
    press(&mut app, KeyCode::Tab);

    assert!(app.is_loading());
    assert_eq!(
        selected_name(&app),
        Some("b"),
        "the selection is on b again once the filter shows it"
    );
}

#[test]
fn selection_stays_when_workspace_filter_turned_on_while_list_loads_shows_it() {
    let mut app = app_loading_rows_in_workspace(&LOAD_ORDER, &["a", "b", "d"]);
    press(&mut app, KeyCode::Down);

    press(&mut app, KeyCode::Tab);
    app.finish_loading();

    assert_eq!(listed_names(&app), ["d", "b", "a"]);
    assert_eq!(
        selected_name(&app),
        Some("b"),
        "the selection stays on b after the load's end"
    );
}

#[test]
fn first_result_is_selected_after_selection_moved_on_loaded_list_while_search_runs() {
    type Selection = fn(&mut App);
    let cases: [(&str, Selection); 3] = [
        ("Down", |app| press(app, KeyCode::Down)),
        ("wheel", |app| app.scroll_mouse(1, 17)),
        ("click", |app| {
            let second_row = 6;
            assert!(app.handle_list_click(second_row, Rect::new(0, 0, 80, 17)));
        }),
    ];
    for (input, select) in cases {
        let mut app = app_listing(
            vec![titled_row("c", 3), titled_row("b", 2), titled_row("a", 1)],
            ToolDisplayMode::Hidden,
        );
        // Every row's project matches. The app applies the search's results
        // only when the test settles the search.
        type_query(&mut app, "project");
        select(&mut app);
        assert_eq!(selected_name(&app), Some("b"), "{input} selects b");

        app.settle_search_for_test();

        assert_eq!(listed_names(&app), ["c", "b", "a"]);
        assert_eq!(
            selected_name(&app),
            Some("c"),
            "after {input}, the search results select their first row"
        );
    }
}

#[test]
fn load_end_clears_open_and_rename_statuses() {
    for (code, modifiers) in [
        (KeyCode::Enter, KeyModifiers::empty()),
        (KeyCode::F(2), KeyModifiers::empty()),
    ] {
        let mut app = app_loading_with_row(PathBuf::from("plain.jsonl"));
        press_with(&mut app, code, modifiers);
        assert!(
            status_text(&app).is_some_and(|status| status.ends_with("while the list loads")),
            "{code:?} with {modifiers:?} shows a status that names the load: {:?}",
            status_text(&app)
        );

        app.finish_loading();

        assert_eq!(
            status_text(&app),
            None,
            "the load's end clears the status {code:?} with {modifiers:?} showed"
        );
    }
}

#[test]
fn load_end_keeps_status_set_after_open_status() {
    let path = PathBuf::from("plain.jsonl");
    let mut app = app_loading_with_row(path.clone());
    press(&mut app, KeyCode::Enter);
    app.finish_rename(
        &path,
        "title",
        Err(crate::error::AppError::ConfigError("refused".to_owned())),
    );

    app.finish_loading();

    assert_eq!(
        status_text(&app),
        Some("Failed to rename: Configuration error: refused")
    );
}

#[test]
fn ctrl_key_without_action_doesnt_type_into_list_query() {
    let row = test_conversation(PathBuf::from("plain.jsonl"), None);
    let mut loaded = app_listing(vec![row], ToolDisplayMode::Hidden);
    let mut loading = app_loading_with_row(PathBuf::from("plain.jsonl"));

    for (list, app) in [("loaded", &mut loaded), ("loading", &mut loading)] {
        press_with(app, KeyCode::Char('g'), KeyModifiers::CONTROL);

        assert_eq!(
            app.query(),
            "",
            "Ctrl+G doesn't type into the {list} list's query"
        );
    }
}

/// The text a character pressed with Ctrl and Alt types: the character on
/// Windows, where that is AltGr, and nothing elsewhere.
fn typed_with_ctrl_and_alt(character: &'static str) -> &'static str {
    if cfg!(windows) { character } else { "" }
}

#[test]
fn ctrl_alt_character_types_into_list_query_on_windows_alone() {
    let row = test_conversation(PathBuf::from("plain.jsonl"), None);
    let mut app = app_listing(vec![row], ToolDisplayMode::Hidden);

    press_with(
        &mut app,
        KeyCode::Char('@'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    );

    assert_eq!(app.query(), typed_with_ctrl_and_alt("@"));
}

#[test]
fn ctrl_key_without_action_doesnt_type_into_viewer_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    press(&mut app, KeyCode::Char('/'));

    press_with(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);

    assert_eq!(view_state(&app).search_query, "");
}

#[test]
fn ctrl_alt_character_types_into_viewer_search_on_windows_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    press(&mut app, KeyCode::Char('/'));

    press_with(
        &mut app,
        KeyCode::Char('@'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    );

    assert_eq!(view_state(&app).search_query, typed_with_ctrl_and_alt("@"));
}

#[test]
fn enter_with_dialog_open_doesnt_request_open() {
    let home = ClaudeHome::new();
    let path = home.transcript("plain");
    write_conversation(&path, None);
    let mut app = app_with_conversation(&home, path, None);
    app.selected = Some(0);
    app.set_dialog_mode_for_test(DialogMode::Help { scroll: 0 });

    press(&mut app, KeyCode::Enter);

    assert!(!app.is_opening());
}

#[test]
fn enter_with_no_row_selected_doesnt_request_open() {
    let mut app = app_listing(vec![], ToolDisplayMode::Hidden);
    assert_eq!(app.selected(), None);

    press(&mut app, KeyCode::Enter);

    assert!(!app.is_opening());
}

/// Two loaded lists without a selected row: an empty list, and a list with a
/// query matching none of its rows.
fn lists_without_selected_row() -> [(&'static str, App); 2] {
    let empty = app_listing(vec![], ToolDisplayMode::Hidden);
    let mut unmatched = app_listing(
        vec![test_conversation(PathBuf::from("plain.jsonl"), None)],
        ToolDisplayMode::Hidden,
    );
    type_query(&mut unmatched, "zzz");
    unmatched.settle_search_for_test();
    let lists = [("empty list", empty), ("search without results", unmatched)];
    for (name, app) in &lists {
        assert_eq!(app.get_selected_path(), None, "{name}");
    }
    lists
}

#[test]
fn open_select_and_actions_menu_are_unavailable_without_selected_row() {
    for (name, app) in lists_without_selected_row() {
        assert_eq!(
            [
                UserAction::Open,
                UserAction::Select,
                UserAction::ActionsMenu
            ]
            .map(|action| app.availability(action)),
            [ActionAvailability::Unavailable; 3],
            "each needs a session to act on: {name}"
        );
    }
}

#[test]
fn ctrl_x_without_selected_row_doesnt_open_actions_menu() {
    for (name, mut app) in lists_without_selected_row() {
        press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);

        assert!(!app.is_actions_menu_open(), "{name}");
        assert_eq!(status_text(&app), None, "the press stays silent: {name}");
    }
}

#[test]
fn enter_in_truncated_mode_expands_and_collapses_messages_truncated_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_two_truncated_calls_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Truncated);
    press(&mut app, KeyCode::Char('J'));

    press(&mut app, KeyCode::Enter);
    assert_eq!(expanded_tool_count(&app), 2);
    assert!(view_text(&app).contains("five"));
    assert!(view_text(&app).contains("ten"));

    press(&mut app, KeyCode::Enter);
    assert_eq!(expanded_tool_count(&app), 0);
    assert!(!view_text(&app).contains("five"));
    assert!(!view_text(&app).contains("ten"));
}

#[test]
fn enter_in_truncated_mode_expands_bodies_still_collapsed_before_collapsing_any() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_two_truncated_calls_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Truncated);
    let frame = Rect::new(0, 0, 120, 20);
    let row = tool_click_row(&app, frame);
    assert!(click(&mut app, row, frame));
    assert_eq!(expanded_tool_count(&app), 1);

    press(&mut app, KeyCode::Enter);

    assert_eq!(expanded_tool_count(&app), 2);
    assert!(view_text(&app).contains("ten"));
}

#[test]
fn enter_while_typing_search_commits_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    press(&mut app, KeyCode::Char('/'));
    for c in "Ran".chars() {
        press(&mut app, KeyCode::Char(c));
    }

    press(&mut app, KeyCode::Enter);
    finish_view_search(&mut app);

    if let AppMode::View(state) = app.app_mode() {
        assert_eq!(state.search_mode, ViewSearchMode::Active);
    }
    assert_eq!(expanded_tool_count(&app), 0);
}

pub(super) fn search_view_for(app: &mut App, query: &str) {
    press(app, KeyCode::Char('/'));
    for c in query.chars() {
        press(app, KeyCode::Char(c));
    }
    press(app, KeyCode::Enter);
    finish_view_search(app);
}

pub(super) fn view_state(app: &App) -> &ViewState {
    match app.app_mode() {
        AppMode::View(state) => state,
        _ => unreachable!(),
    }
}

/// The terms coloured on the current stop's rows, in order, each with its
/// row.
fn current_stop_term_ranges(app: &App) -> Vec<crate::tui::viewer::RowRange> {
    let state = view_state(app);
    let rows = state
        .current_stop_rows
        .clone()
        .expect("the current stop's rows are found");
    let query = crate::search::lexical::stops::StopQuery::parse(&state.search_query);
    crate::tui::viewer::term_highlights(
        &state.rendered_lines,
        rows,
        crate::tui::viewer::row_content_column(state.show_timing),
        &query.finder(),
    )
}

/// The terms coloured on the current stop's rows, in order.
pub(super) fn current_stop_terms(app: &App) -> Vec<String> {
    let state = view_state(app);
    current_stop_term_ranges(app)
        .into_iter()
        .map(|range| state.rendered_lines[range.row].text()[range.bytes].to_owned())
        .collect()
}

#[test]
fn n_and_capital_n_step_through_each_stop_and_wrap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stops.jsonl");
    write_named_conversation(&path, "cache rebuild first\nthen\ncache rebuild again");
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);

    search_view_for(&mut app, "rebuild cache");
    let state = view_state(&app);
    assert_eq!(state.search_stops.stops.len(), 2);
    assert_eq!(state.search_stops.position, StopPosition::On(0));

    press(&mut app, KeyCode::Char('n'));
    assert_eq!(view_state(&app).search_stops.position, StopPosition::On(1));
    press(&mut app, KeyCode::Char('n'));
    assert_eq!(view_state(&app).search_stops.position, StopPosition::On(0));
    press(&mut app, KeyCode::Char('N'));
    assert_eq!(view_state(&app).search_stops.position, StopPosition::On(1));
    assert_eq!(current_stop_terms(&app), ["cache", "rebuild"]);
}

#[test]
fn resize_that_moves_break_keeps_stop_without_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wrapped.jsonl");
    write_named_conversation(&path, &format!("{} cache rebuild", "word ".repeat(30)));
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    search_view_for(&mut app, "cache rebuild");

    let mut crossed_rows = false;
    for frame_width in 40..=100 {
        resize_view(&mut app, frame_width);
        let state = view_state(&app);
        assert_eq!(state.pending_search, None, "frame width {frame_width}");
        assert_eq!(state.search_stops.stops.len(), 1);
        assert_eq!(current_stop_terms(&app), ["cache", "rebuild"]);
        crossed_rows |= state.current_stop_rows.clone().unwrap().len() > 1;
    }
    assert!(crossed_rows);
}

/// Resize the open view to `frame_width` and show its rows.
fn resize_view(app: &mut App, frame_width: usize) {
    app.check_view_resize(frame_width);
    finish_view_render(app, 17);
}

/// A frame width at which the only stop's line covers two rows.
fn width_breaking_the_stop(app: &mut App) -> usize {
    (40..=100)
        .find(|&frame_width| {
            resize_view(app, frame_width);
            view_state(app)
                .current_stop_rows
                .clone()
                .is_some_and(|rows| rows.len() == 2)
        })
        .expect("a width that breaks the line")
}

/// A frame width at which the current stop's two terms show on two rows.
fn width_breaking_between_terms(app: &mut App) -> usize {
    (40..=100)
        .find(|&frame_width| {
            resize_view(app, frame_width);
            let terms = current_stop_term_ranges(app);
            terms.len() == 2 && terms[0].row != terms[1].row
        })
        .expect("a width that breaks between the terms")
}

#[test]
fn stepping_onto_stop_whose_terms_start_on_bottom_row_shows_both_terms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wrapped.jsonl");
    write_named_conversation(&path, &format!("{} cache rebuild", "word ".repeat(400)));
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    search_view_for(&mut app, "cache rebuild");
    width_breaking_between_terms(&mut app);
    let viewport_height = 17;
    let terms = current_stop_term_ranges(&app);
    let (first, last) = (terms[0].row, terms[1].row);
    if let AppMode::View(state) = &mut app.app_mode {
        state.scroll_offset = first + 1 - viewport_height;
    }

    press(&mut app, KeyCode::Char('n'));

    let state = view_state(&app);
    let viewport = state.scroll_offset..state.scroll_offset + viewport_height;
    assert!(
        viewport.contains(&first) && viewport.contains(&last),
        "both terms show: rows {first} and {last} in {viewport:?}"
    );
}

#[test]
fn resize_while_typing_search_keeps_stop() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wrapped.jsonl");
    write_named_conversation(&path, &format!("{} cache rebuild", "word ".repeat(30)));
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    press(&mut app, KeyCode::Char('/'));
    for c in "cache rebuild".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    finish_view_search(&mut app);
    assert_eq!(view_state(&app).search_mode, ViewSearchMode::Typing);

    let frame_width = width_breaking_the_stop(&mut app);
    resize_view(&mut app, frame_width + 20);

    let state = view_state(&app);
    assert_eq!(state.search_mode, ViewSearchMode::Typing);
    assert_eq!(state.search_stops.stops.len(), 1);
    assert_eq!(current_stop_terms(&app), ["cache", "rebuild"]);
}

#[test]
fn right_arrow_expands_focused_run_and_focuses_its_first_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);

    press(&mut app, KeyCode::Right);

    assert_eq!(expanded_tool_count(&app), 1);
    assert!(view_text(&app).contains("(expanded):"));
    assert_eq!(focused_call(&app), Some(0));
}

#[test]
fn right_arrow_on_expanded_run_focuses_its_first_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Enter);
    assert_eq!(focused_call(&app), None);

    press(&mut app, KeyCode::Right);

    assert_eq!(expanded_tool_count(&app), 1);
    assert_eq!(focused_call(&app), Some(0));
}

#[test]
fn right_arrow_expands_calls_truncated_input_and_then_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    assert!(!view_text(&app).contains("five"));

    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 2);
    assert!(view_text(&app).contains("five"));
    assert_eq!(focused_call(&app), Some(0));

    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 2);
    assert_eq!(focused_call(&app), Some(0));
}

#[test]
fn right_arrow_on_call_with_nothing_to_expand_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(focused_call(&app), Some(1));

    press(&mut app, KeyCode::Right);

    assert_eq!(expanded_tool_count(&app), 1);
    assert_eq!(focused_call(&app), Some(1));
}

#[test]
fn left_arrow_collapses_expanded_area_then_leaves_call_then_collapses_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 2);

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 1);
    assert!(!view_text(&app).contains("five"));
    assert_eq!(focused_call(&app), Some(0));

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 1);
    assert_eq!(focused_call(&app), None);
    assert_eq!(focused_message(&app), Some(1));

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 0);
    assert!(!view_text(&app).contains("(expanded):"));

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 0);
    assert_eq!(focused_message(&app), Some(1));
}

#[test]
fn enter_on_call_whose_input_has_nothing_to_expand_toggles_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(focused_call(&app), Some(2));
    assert!(!view_text(&app).contains("r6"));

    press(&mut app, KeyCode::Enter);
    assert_eq!(expanded_tool_count(&app), 2);
    assert!(view_text(&app).contains("r6"));

    press(&mut app, KeyCode::Enter);
    assert_eq!(expanded_tool_count(&app), 1);
    assert!(!view_text(&app).contains("r6"));
    assert_eq!(focused_call(&app), Some(2));
}

#[test]
fn enter_on_call_whose_result_has_nothing_to_expand_toggles_its_input() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);

    press(&mut app, KeyCode::Enter);

    assert_eq!(expanded_tool_count(&app), 2);
    assert!(view_text(&app).contains("five"));
}

#[test]
fn right_arrow_on_call_with_input_and_result_truncated_expands_both_together() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_doubly_truncated_call(&dir);

    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 3);
    assert!(view_text(&app).contains("five"));
    assert!(view_text(&app).contains("r6"));
    assert_eq!(stop(&app), (Some(1), Some(0)));

    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 3);
    assert_eq!(stop(&app), (Some(1), Some(0)));
}

#[test]
fn left_arrow_on_call_with_input_and_result_expanded_collapses_both_then_leaves_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_doubly_truncated_call(&dir);
    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 3);

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 1);
    assert!(!view_text(&app).contains("five"));
    assert!(!view_text(&app).contains("r6"));
    assert_eq!(stop(&app), (Some(1), Some(0)));

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 1);
    assert_eq!(stop(&app), (Some(1), None));
}

#[test]
fn enter_on_call_with_input_and_result_truncated_expands_and_collapses_both() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_doubly_truncated_call(&dir);

    press(&mut app, KeyCode::Enter);
    assert_eq!(expanded_tool_count(&app), 3);
    assert!(view_text(&app).contains("five"));
    assert!(view_text(&app).contains("r6"));

    press(&mut app, KeyCode::Enter);
    assert_eq!(expanded_tool_count(&app), 1);
    assert!(!view_text(&app).contains("five"));
    assert!(!view_text(&app).contains("r6"));
    assert_eq!(stop(&app), (Some(1), Some(0)));
}

#[test]
fn enter_on_call_expands_body_still_collapsed_before_collapsing_any() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_doubly_truncated_call(&dir);
    let frame = Rect::new(0, 0, 120, 20);
    let input_rows = if let AppMode::View(state) = app.app_mode() {
        let input = &state.call_ranges[0].input;
        input.start_line..input.end_line
    } else {
        unreachable!()
    };
    let row = click_row_in(&app, frame, input_rows);
    assert!(click(&mut app, row, frame));
    assert!(view_text(&app).contains("five"));
    assert!(!view_text(&app).contains("r6"));
    press(&mut app, KeyCode::Right);
    assert_eq!(stop(&app), (Some(1), Some(0)));

    press(&mut app, KeyCode::Enter);

    assert_eq!(expanded_tool_count(&app), 3);
    assert!(view_text(&app).contains("r6"));
}

#[test]
fn j_and_k_walk_runs_calls_and_step_out_at_its_ends() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    assert_eq!(focused_call(&app), Some(0));

    press(&mut app, KeyCode::Char('J'));
    assert_eq!(focused_call(&app), Some(1));
    press(&mut app, KeyCode::Char(']'));
    assert_eq!(focused_call(&app), Some(2));

    press(&mut app, KeyCode::Char('J'));
    assert_eq!(stop(&app), (Some(2), None));

    press(&mut app, KeyCode::Char('['));
    assert_eq!(stop(&app), (Some(1), Some(2)));
}

#[test]
fn j_from_message_above_lands_on_runs_first_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('K'));
    assert_eq!(stop(&app), (Some(0), None));

    press(&mut app, KeyCode::Char('J'));

    assert_eq!(stop(&app), (Some(1), Some(0)));
}

#[test]
fn k_at_runs_first_call_leaves_for_message_above() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    assert_eq!(stop(&app), (Some(1), Some(0)));

    press(&mut app, KeyCode::Char('K'));

    assert_eq!(stop(&app), (Some(0), None));
}

#[test]
fn left_then_j_leaves_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Left);
    assert_eq!(stop(&app), (Some(1), None));

    press(&mut app, KeyCode::Char('J'));

    assert_eq!(stop(&app), (Some(2), None));
    assert!(view_text(&app).contains("(expanded):"));
}

#[test]
fn every_step_forward_through_run_is_undone_by_one_step_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('K'));
    assert_eq!(stop(&app), (Some(0), None));

    let mut forward = vec![stop(&app)];
    for _ in 0..4 {
        press(&mut app, KeyCode::Char('J'));
        forward.push(stop(&app));
    }
    assert_eq!(forward.last(), Some(&(Some(2), None)), "{forward:?}");

    let mut backward = vec![stop(&app)];
    for _ in 0..4 {
        press(&mut app, KeyCode::Char('K'));
        backward.push(stop(&app));
    }
    backward.reverse();

    assert_eq!(forward, backward);
}

#[test]
fn arrows_without_message_navigation_do_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.jsonl");
    write_tool_run_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);

    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Left);

    assert_eq!(expanded_tool_count(&app), 0);
    assert_eq!(focused_call(&app), None);
}

#[test]
fn y_on_call_copies_its_header_full_input_and_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    app.set_clipboard_writer_for_test(record_copied_text);
    press(&mut app, KeyCode::Right);

    let copied = copied_by(&mut app, KeyCode::Char('y'));

    let [first] = copied.as_slice() else {
        panic!("y copied {copied:?}, not one text");
    };
    assert!(first.starts_with("Bash: one"), "{first}");
    assert!(first.contains("five"), "{first}");
    assert!(first.ends_with("\n\nok"), "{first}");
    assert_eq!(
        app.status_message.as_ref().map(|(text, _)| text.as_str()),
        Some("Call copied to clipboard")
    );

    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Char('J'));

    assert_eq!(
        copied_by(&mut app, KeyCode::Char('y')),
        vec!["Bash: ls\n\nr1\nr2\nr3\nr4\nr5\nr6".to_string()]
    );
}

#[test]
fn y_on_write_call_copies_its_header_every_line_it_wrote_and_its_result() {
    let content: String = (1..=12).map(|n| format!("line {n}\n")).collect();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("write.jsonl");
    let call = serde_json::json!({"type": "assistant", "timestamp": "2024-01-01T00:00:01Z",
        "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1",
            "name": "Write", "input": {"file_path": "notes.md", "content": content}}]}});
    let lines = [
        r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"intro"}}"#.to_owned(),
        call.to_string(),
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"File created successfully at: notes.md"}]}}"#.to_owned(),
        r#"{"type":"user","timestamp":"2024-01-01T00:00:02Z","message":{"role":"user","content":"outro"}}"#.to_owned(),
    ];
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    app.set_clipboard_writer_for_test(record_copied_text);
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Right);
    assert!(
        !view_text(&app).contains("line 12"),
        "the viewer shows the call truncated"
    );

    assert_eq!(
        copied_by(&mut app, KeyCode::Char('y')),
        [format!(
            "Write: notes.md\n{}\n\nFile created successfully at: notes.md",
            content.trim_end()
        )]
    );
}

#[test]
fn y_with_no_call_focused_copies_message() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    app.set_clipboard_writer_for_test(record_copied_text);
    press(&mut app, KeyCode::Char('K'));

    let copied = copied_by(&mut app, KeyCode::Char('y'));

    assert_eq!(copied, vec!["intro".to_string()]);
    assert_eq!(
        app.status_message.as_ref().map(|(text, _)| text.as_str()),
        Some("Message copied to clipboard")
    );
}

#[test]
fn click_clears_call_focus() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    let frame = Rect::new(0, 0, 120, 20);
    let row = tool_click_row(&app, frame);

    assert!(click(&mut app, row, frame));

    assert_eq!(focused_call(&app), None);
}

#[test]
fn leaving_summary_mode_clears_call_focus() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);

    press(&mut app, KeyCode::Char('t'));

    assert_eq!(focused_call(&app), None);
}

#[test]
fn scroll_that_moves_message_focus_clears_call_focus() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);

    app.handle_key(KeyCode::Char('G'), KeyModifiers::empty(), SHORT_VIEWPORT);

    assert_eq!(focused_message(&app), Some(2));
    assert_eq!(focused_call(&app), None);
}

/// A viewport too short to hold the three-call run, so scrolling has to move
/// the focus through it.
const SHORT_VIEWPORT: usize = 3;

#[test]
fn scrolling_through_expanded_run_moves_focus_call_by_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    assert_eq!(focused_call(&app), Some(0));

    let second = call_start(&app, 1);
    scroll_to(&mut app, second, SHORT_VIEWPORT);
    assert_eq!(focused_call(&app), Some(1));

    let third = call_start(&app, 2);
    scroll_to(&mut app, third, SHORT_VIEWPORT);
    assert_eq!(focused_call(&app), Some(2));

    let first = call_start(&app, 0);
    scroll_to(&mut app, first, SHORT_VIEWPORT);
    assert_eq!(focused_call(&app), Some(0));
}

/// Tall enough to hold two of the run's calls, so a scroll that leaves the
/// focused one on screen has an earlier call to fall back to.
const TWO_CALL_VIEWPORT: usize = 8;

#[test]
fn scroll_that_leaves_focused_call_on_screen_keeps_it_focused() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    let second = call_start(&app, 1);
    scroll_to(&mut app, second, TWO_CALL_VIEWPORT);
    app.handle_key(KeyCode::Char(']'), KeyModifiers::empty(), TWO_CALL_VIEWPORT);
    assert_eq!(stop(&app), (Some(1), Some(2)));

    app.handle_key(KeyCode::Down, KeyModifiers::empty(), TWO_CALL_VIEWPORT);

    assert_eq!(stop(&app), (Some(1), Some(2)));
}

#[test]
fn scrolling_runs_calls_off_bottom_keeps_run_focused() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    let first = call_start(&app, 0);
    scroll_to(&mut app, first, SHORT_VIEWPORT);
    assert_eq!(stop(&app), (Some(1), Some(0)));

    scroll_to(&mut app, 0, SHORT_VIEWPORT);

    assert_eq!(stop(&app), (Some(1), None));
}

/// Holds three of the short fixture's messages.
const PAGE_VIEWPORT: usize = 5;

#[test]
fn paging_down_past_focused_message_focuses_top_of_screen() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_short_messages(&dir);
    for _ in 0..2 {
        app.handle_key(KeyCode::Char(']'), KeyModifiers::empty(), PAGE_VIEWPORT);
    }
    assert_eq!(focused_message(&app), Some(2));

    for _ in 0..2 {
        app.handle_key(KeyCode::PageDown, KeyModifiers::empty(), PAGE_VIEWPORT);
    }

    assert_eq!(focused_message(&app), Some(5));
    assert_eq!(message_start(&app, 5), scroll_offset(&app));
}

#[test]
fn paging_up_past_focused_message_focuses_bottom_of_screen() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_short_messages(&dir);
    for _ in 0..6 {
        app.handle_key(KeyCode::Char(']'), KeyModifiers::empty(), PAGE_VIEWPORT);
    }
    assert_eq!(focused_message(&app), Some(6));

    for _ in 0..2 {
        app.handle_key(KeyCode::PageUp, KeyModifiers::empty(), PAGE_VIEWPORT);
    }

    assert_eq!(focused_message(&app), Some(2));
    let first_row_below_screen = scroll_offset(&app) + PAGE_VIEWPORT;
    assert!(message_start(&app, 3) >= first_row_below_screen);
}

#[test]
fn scrolling_back_into_run_focuses_call_on_screen_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);
    press(&mut app, KeyCode::Right);
    app.handle_key(KeyCode::Char('G'), KeyModifiers::empty(), SHORT_VIEWPORT);
    assert_eq!(focused_call(&app), None);

    let third = call_start(&app, 2);
    scroll_to(&mut app, third, SHORT_VIEWPORT);

    assert_eq!(focused_message(&app), Some(1));
    assert_eq!(focused_call(&app), Some(2));
}

#[test]
fn scrolling_over_collapsed_run_never_focuses_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_focused_tool_run(&dir);

    for _ in 0..12 {
        app.handle_key(KeyCode::Down, KeyModifiers::empty(), SHORT_VIEWPORT);
        assert_eq!(focused_call(&app), None);
    }
}

#[test]
fn cancel_rename_keeps_existing_title() {
    let home = ClaudeHome::new();
    let path = home.transcript("abc123");
    write_conversation(&path, Some("old"));
    let mut app = app_with_conversation(&home, path, Some("old".to_string()));

    app.start_rename();
    assert!(matches!(app.dialog_mode, DialogMode::Rename { .. }));
    app.handle_rename_key(KeyCode::Esc, KeyModifiers::empty());

    assert_eq!(app.conversations[0].custom_title, Some("old".to_string()));
    assert_eq!(app.dialog_mode, DialogMode::None);
}

#[test]
fn configured_rename_key_starts_rename() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc123.jsonl");
    write_conversation(&path, None);
    let keys = KeyBindings {
        rename: KeyBinding {
            code: KeyCode::Char('t'),
            modifiers: KeyModifiers::CONTROL,
        },
    };
    let mut app = App::new_with_options(
        vec![test_conversation(path, None)],
        ToolDisplayMode::Hidden,
        false,
        keys,
        Vec::new(),
        TuiSearchOptions::default(),
        test_environment(Vec::new(), None),
    );

    app.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL, 10);

    assert!(matches!(app.dialog_mode, DialogMode::Rename { .. }));
}

#[test]
fn bare_r_remains_search_input() {
    let home = ClaudeHome::new();
    let path = home.transcript("abc123");
    write_conversation(&path, None);
    let mut app = app_with_conversation(&home, path, None);

    app.handle_key(KeyCode::Char('r'), KeyModifiers::empty(), 10);

    assert_eq!(app.query(), "r");
    assert_eq!(app.dialog_mode, DialogMode::None);
}

#[test]
fn submit_rename_reparses_and_updates_search_index() {
    let home = ClaudeHome::new();
    let path = home.transcript("abc123");
    write_conversation(&path, Some("old"));
    let mut app = app_with_conversation(&home, path, Some("old".to_string()));

    app.start_rename();
    app.handle_rename_key(KeyCode::Char('u'), KeyModifiers::CONTROL);
    app.handle_rename_key(KeyCode::Char('n'), KeyModifiers::empty());
    app.handle_rename_key(KeyCode::Char('e'), KeyModifiers::empty());
    app.handle_rename_key(KeyCode::Char('w'), KeyModifiers::empty());
    app.handle_rename_key(KeyCode::Enter, KeyModifiers::empty());
    serve_list_change(&mut app);
    serve_session_refresh(&mut app);

    assert_eq!(app.conversations[0].custom_title, Some("new".to_string()));
    assert!(found_rows(&app, "new").contains(&0));
    assert!(found_rows(&app, "old").is_empty());
}

#[test]
fn submit_rename_preserves_selected_path() {
    let home = ClaudeHome::new();
    let first = home.transcript("first");
    let second = home.transcript("second");
    write_conversation(&first, None);
    write_conversation(&second, None);
    let mut app = app_reading(
        vec![
            test_conversation(first, None),
            test_conversation(second.clone(), None),
        ],
        home.environment(),
    );
    app.selected = Some(1);

    app.start_rename();
    app.handle_rename_key(KeyCode::Char('n'), KeyModifiers::empty());
    app.handle_rename_key(KeyCode::Enter, KeyModifiers::empty());
    serve_list_change(&mut app);

    assert_eq!(app.get_selected_path().as_deref(), Some(second.as_path()));
}

#[test]
fn submit_empty_rename_clears_searchable_title() {
    let home = ClaudeHome::new();
    let path = home.transcript("abc123");
    write_conversation(&path, Some("old"));
    let mut app = app_with_conversation(&home, path, Some("old".to_string()));

    app.start_rename();
    app.handle_rename_key(KeyCode::Char('u'), KeyModifiers::CONTROL);
    app.handle_rename_key(KeyCode::Enter, KeyModifiers::empty());
    serve_list_change(&mut app);
    serve_session_refresh(&mut app);

    assert_eq!(app.conversations[0].custom_title, None);
    assert!(found_rows(&app, "old").is_empty());
}

/// The rows `query` finds among `app`'s, searched off the drawing thread, as
/// the search worker searches: a row read on from its stored copy reads its
/// search texts from the session cache.
fn found_rows(app: &App, query: &str) -> Vec<usize> {
    let (conversations, searchable) = (&app.conversations, &app.searchable);
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                search::search(
                    conversations,
                    searchable,
                    query,
                    crate::clock::TestClock::start_local(),
                )
            })
            .join()
            .unwrap()
    })
}

fn app_with_codex_conversation(dir: &tempfile::TempDir) -> App {
    let path = write_codex_rollout(dir.path());
    let conversation = Conversation {
        source: crate::history::Source::Codex,
        session_id: CODEX_SESSION_ID.to_string(),
        ..test_conversation(path, None)
    };
    app_listing(vec![conversation], ToolDisplayMode::Hidden)
}

/// A Codex rollout is named for a timestamp and its thread id together, so a
/// pasted id matches no file name.
#[test]
fn pasted_session_id_selects_conversation_that_states_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);

    app.set_query_for_test(CODEX_SESSION_ID);
    app.update_filter();

    assert_eq!(app.filtered(), [0]);
    assert!(app.is_session_id_query());
    assert_eq!(app.unresolved_session_id(), None);
}

/// The row keeps the id as Codex wrote it; only the query is in uppercase.
#[test]
fn session_id_pasted_in_uppercase_selects_its_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);

    app.set_query_for_test(&CODEX_SESSION_ID.to_ascii_uppercase());
    app.update_filter();

    assert_eq!(app.filtered(), [0]);
    assert_eq!(app.unresolved_session_id(), None);
    assert_eq!(app.conversations[0].session_id, CODEX_SESSION_ID);
}

#[test]
fn session_id_no_agent_stores_empties_list_and_names_id() {
    const ABSENT: &str = "019f0000-0000-7000-8000-0000000000ff";
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);

    app.set_query_for_test(ABSENT);
    app.update_filter();

    assert!(app.filtered().is_empty());
    assert!(app.is_session_id_query());
    assert_eq!(app.unresolved_session_id(), Some(ABSENT));
}

/// An OpenCode or Kimi id is shaped unlike a UUID, and a miss on one is an
/// unknown session id, as for a UUID.
#[test]
fn unknown_opencode_or_kimi_session_id_empties_list_and_names_id() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);

    for absent in ["ses_019b3a2f6c1eVn8tQxL0mZ4kRp", "session_20260907_absent"] {
        app.set_query_for_test(absent);
        app.update_filter();

        assert!(app.filtered().is_empty(), "{absent} listed a session");
        assert!(app.is_session_id_query(), "{absent} ran as a text search");
        assert_eq!(app.unresolved_session_id(), Some(absent));
    }
}

/// A partial OpenCode id is text, so it must search transcripts rather than
/// report a session absent.
#[test]
fn partial_opencode_session_id_is_text_search() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);

    app.set_query_for_test("ses_019b3a2f");
    app.update_filter();

    assert!(!app.is_session_id_query());
    assert_eq!(app.unresolved_session_id(), None);
}

/// One character short of an id, the query is text, so the list must not
/// mark it as a session id.
#[test]
fn id_one_character_short_is_text_search() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);

    app.set_query_for_test(&CODEX_SESSION_ID[..CODEX_SESSION_ID.len() - 1]);
    app.update_filter();

    assert!(!app.is_session_id_query());
    assert_eq!(app.unresolved_session_id(), None);
}

/// The documented way to reach a transcript that quotes an id: the lookup must
/// let a quoted query through to ordinary search.
#[test]
fn quoted_session_id_searches_transcripts_instead() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_codex_rollout(dir.path());
    let mut conversation = Conversation {
        source: crate::history::Source::Codex,
        session_id: "019f0000-0000-7000-8000-0000000000fe".to_string(),
        ..test_conversation(path, None)
    };
    conversation.full_text = format!("resumed {CODEX_SESSION_ID} yesterday");
    conversation.search_text_lower = search::normalize_for_search(&conversation.full_text);
    let mut app = app_listing(vec![conversation], ToolDisplayMode::Hidden);

    app.set_query_for_test(&format!("\"{CODEX_SESSION_ID}\""));
    app.update_filter();

    assert_eq!(app.filtered(), [0]);
    assert!(!app.is_session_id_query());
}

#[test]
fn clearing_query_clears_unresolved_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);
    app.set_query_for_test("019f0000-0000-7000-8000-0000000000ff");
    app.update_filter();
    assert!(app.unresolved_session_id().is_some());

    app.set_query_for_test("");
    app.update_filter();

    assert!(!app.is_session_id_query());
    assert_eq!(app.unresolved_session_id(), None);
    assert_eq!(app.filtered(), [0]);
}

#[test]
fn ctrl_l_lists_filters_load_ran_under() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);
    app.set_active_filters(vec![crate::history::FilterTerm::new(
        "since",
        "2026-08-17 13:45",
    )]);

    app.handle_key(KeyCode::Char('l'), KeyModifiers::CONTROL, 17);
    assert_eq!(*app.dialog_mode(), DialogMode::ActiveFilters);

    press(&mut app, KeyCode::Esc);
    assert_eq!(*app.dialog_mode(), DialogMode::None);
}

/// An unfiltered load has nothing to list, and the key must not steal a
/// keystroke to say so.
#[test]
fn ctrl_l_does_nothing_when_no_filter_is_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);

    app.handle_key(KeyCode::Char('l'), KeyModifiers::CONTROL, 17);

    assert_eq!(*app.dialog_mode(), DialogMode::None);
}

/// A load learns what it cannot read only while it runs, so the term joins
/// the list after the filters the load started under.
#[test]
fn term_load_adds_is_listed_by_ctrl_l() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_with_codex_conversation(&dir);
    let ignored =
        crate::history::FilterTerm::new("Codex", "3 ignored: compressed sessions unsupported");
    app.add_active_filter(ignored.clone());

    app.handle_key(KeyCode::Char('l'), KeyModifiers::CONTROL, 17);

    assert_eq!(*app.dialog_mode(), DialogMode::ActiveFilters);
    assert_eq!(app.active_filters().collect::<Vec<_>>(), [&ignored]);
}

#[test]
fn copying_session_id_of_listed_conversation_yields_listed_id_not_file_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_codex_rollout(dir.path());
    let conversation = Conversation {
        source: crate::history::Source::Codex,
        session_id: CODEX_SESSION_ID.to_string(),
        ..test_conversation(path, None)
    };
    let mut app = app_over_cached_sessions(vec![conversation], ToolDisplayMode::Hidden);
    app.selected = Some(0);
    app.enter_view_mode(80);
    app.set_clipboard_writer_for_test(record_copied_text);

    let copied = copied_by(&mut app, KeyCode::Char('I'));

    assert_eq!(copied, vec![CODEX_SESSION_ID.to_string()]);
}

#[test]
fn copying_session_id_of_directly_opened_file_reads_its_header() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_codex_rollout(dir.path());
    let mut app = App::new_single_file_read(
        path,
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );
    app.set_clipboard_writer_for_test(record_copied_text);

    let copied = copied_by(&mut app, KeyCode::Char('I'));

    assert_eq!(copied, vec![CODEX_SESSION_ID.to_string()]);
}

#[test]
fn file_that_holds_no_conversation_copies_no_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_codex_rollout(dir.path());
    let header = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned();
    std::fs::write(&path, header + "\n").unwrap();
    let mut app = App::new_single_file_read(
        path,
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );
    app.set_clipboard_writer_for_test(record_copied_text);

    let copied = copied_by(&mut app, KeyCode::Char('I'));

    assert!(copied.is_empty());
    assert_eq!(
        app.status_message.as_ref().map(|(text, _)| text.as_str()),
        Some("Unable to determine session ID")
    );
}

#[test]
fn copying_path_yields_path_not_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_codex_rollout(dir.path());
    let mut app = App::new_single_file_read(
        path.clone(),
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );
    app.set_clipboard_writer_for_test(record_copied_text);

    let copied = copied_by(&mut app, KeyCode::Char('Y'));

    assert_eq!(copied, vec![path.display().to_string()]);
}

#[test]
fn file_opened_by_non_canonical_path_shows_and_copies_path_as_typed() {
    let home = ClaudeHome::new();
    let transcript = home.write("a", 5, &["a question"]);
    let environment = home.environment();
    home.rows(&environment);
    let project = home.project();
    let typed = project
        .join("..")
        .join(project.file_name().unwrap())
        .join(transcript.file_name().unwrap());
    let file = DirectFile::canonicalise(typed.clone(), environment.canonicaliser()).unwrap();
    assert_ne!(file.canonical, typed, "the typed path is not canonical");
    let mut app = App::new_single_file(
        file,
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        environment,
    );
    app.serve_direct_file_read();
    super::test_waits::finish_pending_view_reload(&mut app, 20);
    app.set_clipboard_writer_for_test(record_copied_text);

    press(&mut app, KeyCode::Char('p'));
    let shown = app.status_message.as_ref().map(|(text, _)| text.clone());
    let copied = copied_by(&mut app, KeyCode::Char('Y'));

    let AppMode::View(state) = app.app_mode() else {
        unreachable!()
    };
    assert!(
        !state.is_copy_missing,
        "the viewer reads the session's copy by its canonical path"
    );
    let typed_text = typed.display().to_string();
    assert_eq!(
        shown.as_ref(),
        Some(&typed_text),
        "path display (`p`) shows the path as typed"
    );
    assert_eq!(
        copied,
        vec![typed_text],
        "path copy (`Y`) copies the path as typed"
    );
}

/// `rearview <file>` canonicalises the typed path once, as it opens, then
/// reads the session by finding the canonical path below a root: the read
/// canonicalises the root and the cache directory, not the file.
#[test]
fn file_opened_directly_canonicalises_typed_path_once_and_its_root() {
    use crate::history::provider::walk::test_support::CountingCanonicaliser;
    let home = ClaudeHome::new();
    let transcript = home.write("a", 5, &["a question"]);
    let canonicaliser = Arc::new(CountingCanonicaliser::default());
    let environment = home.environment().with_canonicaliser(canonicaliser.clone());
    let cache_directory = environment.cache_base().path().to_path_buf();
    let file = DirectFile::canonicalise(transcript.clone(), environment.canonicaliser()).unwrap();
    let mut app = App::new_single_file(
        file,
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        environment,
    );

    app.serve_direct_file_read();
    super::test_waits::finish_pending_view_reload(&mut app, 20);

    let AppMode::View(state) = app.app_mode() else {
        unreachable!()
    };
    assert!(!state.is_copy_missing, "the viewer reads the session");
    assert_eq!(
        canonicaliser.canonicalised(),
        [transcript, home.root().path, cache_directory],
        "the open canonicalises the typed path, the root and the cache directory, each once"
    );
}

#[test]
fn exporting_to_clipboard_copies_generated_content() {
    const JSONL_EXPORT_OPTION: usize = 3;

    let dir = tempfile::tempdir().unwrap();
    let path = write_codex_rollout(dir.path());
    let mut app = App::new_single_file_read(
        path.clone(),
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );
    app.set_clipboard_writer_for_test(record_copied_text);

    let copied = copied_during(&mut app, |app| {
        app.perform_export(JSONL_EXPORT_OPTION, true)
    });

    assert_eq!(copied, vec![std::fs::read_to_string(&path).unwrap()]);
    assert_eq!(
        app.status_message.as_ref().map(|(text, _)| text.as_str()),
        Some("Conversation copied to clipboard")
    );
}

/// A user message, then the report of a background agent, written as
/// Claude Code records it.
fn write_task_report_conversation(path: &std::path::Path) {
    use crate::history::task_notification::test_support::AGENT_REPORT;
    let lines = [
        r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"intro"}}"#.to_string(),
        serde_json::json!({
            "type": "user",
            "timestamp": "2024-01-01T00:00:02Z",
            "message": {"role": "user", "content": AGENT_REPORT}
        })
        .to_string(),
    ];
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

#[test]
fn right_arrow_expands_focused_task_report_and_left_arrow_collapses_it() {
    use crate::history::task_notification::test_support::AGENT_REPORT_LAST_LINE;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.jsonl");
    write_task_report_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Truncated);
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(focused_message(&app), Some(1));
    assert!(!view_text(&app).contains(AGENT_REPORT_LAST_LINE));

    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 1);
    assert!(view_text(&app).contains(AGENT_REPORT_LAST_LINE));
    assert_eq!(stop(&app), (Some(1), None));

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 0);
    assert!(!view_text(&app).contains(AGENT_REPORT_LAST_LINE));
    assert_eq!(stop(&app), (Some(1), None));
}

const SUBAGENT_REPLY_LAST_WORD: &str = "report-complete";

/// A user message, then a sub-agent's reply long enough to truncate, as
/// Claude Code records a sub-agent turn.
fn write_subagent_reply_conversation(path: &std::path::Path) {
    let checks: Vec<String> = (1..=40)
        .map(|check| format!("check-{check}:PASS"))
        .collect();
    write_subagent_reply(
        path,
        &format!("{} {SUBAGENT_REPLY_LAST_WORD}", checks.join(" ")),
    );
}

/// A user message, then the sub-agent's reply `reply`, as Claude Code
/// records a sub-agent turn.
pub(super) fn write_subagent_reply(path: &std::path::Path, reply: &str) {
    let lines = [
        r#"{"type":"user","timestamp":"2024-01-01T00:00:00Z","message":{"role":"user","content":"intro"}}"#.to_string(),
        serde_json::json!({
            "type": "progress",
            "timestamp": "2024-01-01T00:00:02Z",
            "data": {
                "type": "agent_progress",
                "agentId": "agent-suite-runner",
                "message": {
                    "type": "assistant",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}
                }
            }
        })
        .to_string(),
    ];
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// The viewer on the session at `path`, its outputs truncated and its
/// sub-agents' turns shown.
pub(super) fn viewer_showing_subagent_turns(path: PathBuf) -> App {
    let mut rows = vec![test_conversation(path, None)];
    cache_rows(&mut rows);
    let show_thinking = true;
    let mut app = App::new_with_options(
        rows,
        ToolDisplayMode::Truncated,
        show_thinking,
        KeyBindings::default(),
        Vec::new(),
        TuiSearchOptions::default(),
        test_environment(Vec::new(), None),
    );
    app.selected = Some(0);
    app.enter_view_mode(80);
    app
}

#[test]
fn right_arrow_expands_focused_subagent_reply_and_left_arrow_collapses_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reply.jsonl");
    write_subagent_reply_conversation(&path);
    let mut app = viewer_showing_subagent_turns(path);
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(focused_message(&app), Some(1));
    assert!(!view_text(&app).contains(SUBAGENT_REPLY_LAST_WORD));

    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 1);
    assert!(view_text(&app).contains(SUBAGENT_REPLY_LAST_WORD));

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 0);
    assert!(!view_text(&app).contains(SUBAGENT_REPLY_LAST_WORD));
}

#[test]
fn right_arrow_in_truncated_mode_expands_every_truncated_body_and_left_arrow_collapses_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_two_truncated_calls_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Truncated);
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(stop(&app), (Some(1), None));
    assert!(!view_text(&app).contains("five"));
    assert!(!view_text(&app).contains("ten"));

    press(&mut app, KeyCode::Right);
    assert_eq!(expanded_tool_count(&app), 2);
    assert!(view_text(&app).contains("five"));
    assert!(view_text(&app).contains("ten"));
    assert_eq!(stop(&app), (Some(1), None));

    press(&mut app, KeyCode::Left);
    assert_eq!(expanded_tool_count(&app), 0);
    assert!(!view_text(&app).contains("five"));
    assert!(!view_text(&app).contains("ten"));
    assert_eq!(stop(&app), (Some(1), None));
}

#[test]
fn right_arrow_in_truncated_mode_on_message_with_nothing_truncated_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_short_tool_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Truncated);
    press(&mut app, KeyCode::Char('J'));
    let text_before = view_text(&app);

    press(&mut app, KeyCode::Right);

    assert_eq!(expanded_tool_count(&app), 0);
    assert_eq!(view_text(&app), text_before);
    assert_eq!(stop(&app), (Some(1), None));
}

#[test]
fn click_in_truncated_mode_toggles_clicked_body_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tool.jsonl");
    write_two_truncated_calls_conversation(&path);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Truncated);
    let frame = Rect::new(0, 0, 120, 20);
    let row = tool_click_row(&app, frame);

    assert!(click(&mut app, row, frame));

    assert_eq!(expanded_tool_count(&app), 1);
    assert!(view_text(&app).contains("five"));
    assert!(!view_text(&app).contains("ten"));
}

/// `code` with `modifiers`, then the render it requested.
fn press_with(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Option<Action> {
    let action = app.handle_key(code, modifiers, 10);
    finish_view_render(app, 10);
    action
}

fn actions_menu_selection(app: &App) -> Option<SessionAction> {
    match app.dialog_mode {
        DialogMode::ActionsMenu { selected, .. } => selected,
        _ => None,
    }
}

fn listed_app(paths: &[&std::path::Path]) -> App {
    for path in paths {
        write_conversation(path, None);
    }
    app_listing(
        paths
            .iter()
            .map(|path| test_conversation(path.to_path_buf(), None))
            .collect(),
        ToolDisplayMode::Hidden,
    )
}

#[test]
fn ctrl_x_opens_actions_menu_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc123.jsonl");
    let mut app = listed_app(&[&path]);

    let action = press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);

    assert!(action.is_none());
    assert_eq!(actions_menu_selection(&app), Some(SessionAction::Resume));
}

/// A row of `source`'s agent, alone in the list.
fn app_listing_a_row_of(source: crate::history::Source) -> App {
    let row = Conversation {
        source,
        ..test_conversation(PathBuf::from("/tmp/abc123.jsonl"), None)
    };
    app_listing(vec![row], ToolDisplayMode::Hidden)
}

/// An OpenCode row whose `fork` declaration is still being read when the
/// menu opens; the sender delivers the declaration.
fn app_reading_opencodes_fork() -> (App, std::sync::mpsc::Sender<bool>) {
    let mut app = app_listing_a_row_of(crate::history::Source::OpenCode);
    app.fork_if_known = |_| None;
    let (finish_read, is_capable) = std::sync::mpsc::channel();
    app.fork_read = Some(ForkRead {
        source: crate::history::Source::OpenCode,
        is_capable,
    });
    (app, finish_read)
}

#[test]
fn fork_shows_as_loading_while_its_declaration_is_read() {
    let (mut app, _finish_read) = app_reading_opencodes_fork();

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    let fork = press_with(&mut app, KeyCode::Char('f'), KeyModifiers::empty());

    assert_eq!(
        app.availability(UserAction::OnSession(SessionAction::Fork)),
        ActionAvailability::Loading
    );
    assert!(fork.is_none());
    assert_eq!(actions_menu_selection(&app), Some(SessionAction::Resume));
}

#[test]
fn menu_shows_fork_once_its_declaration_arrives() {
    for (is_capable, availability) in [
        (true, ActionAvailability::Available),
        (false, ActionAvailability::Unavailable),
    ] {
        let (mut app, finish_read) = app_reading_opencodes_fork();
        press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);

        finish_read.send(is_capable).unwrap();
        app.receive_fork_read();

        assert_eq!(
            app.availability(UserAction::OnSession(SessionAction::Fork)),
            availability
        );
        assert!(!app.is_reading_fork());
    }
}

#[test]
fn another_action_or_closing_menu_doesnt_wait_for_fork_declaration() {
    let (mut app, _finish_read) = app_reading_opencodes_fork();

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    let resume = press_with(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    assert!(matches!(resume, Some(Action::Resume(_))));

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    press_with(&mut app, KeyCode::Esc, KeyModifiers::empty());
    assert_eq!(app.dialog_mode, DialogMode::None);
    assert!(app.is_reading_fork());
}

#[test]
fn letter_or_ctrl_letter_in_actions_menu_picks_its_action() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc123.jsonl");
    let mut app = listed_app(&[&path]);

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    let resume = press_with(&mut app, KeyCode::Char('r'), KeyModifiers::empty());
    assert!(matches!(resume, Some(Action::Resume(ref resumed)) if resumed == &path));
    assert_eq!(app.dialog_mode, DialogMode::None);

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    let fork = press_with(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
    assert!(matches!(fork, Some(Action::ForkResume(ref forked)) if forked == &path));

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    press_with(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert!(matches!(app.dialog_mode, DialogMode::ConfirmDelete { .. }));

    app.dialog_mode = DialogMode::None;
    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    press_with(&mut app, KeyCode::Char('m'), KeyModifiers::empty());
    assert!(matches!(app.dialog_mode, DialogMode::Rename { .. }));
}

#[test]
fn arrows_and_enter_in_actions_menu_pick_selected_action() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc123.jsonl");
    let mut app = listed_app(&[&path]);
    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);

    press_with(&mut app, KeyCode::Up, KeyModifiers::empty());
    assert_eq!(actions_menu_selection(&app), Some(SessionAction::Resume));
    press_with(&mut app, KeyCode::Down, KeyModifiers::empty());
    press_with(&mut app, KeyCode::Char('j'), KeyModifiers::empty());
    assert_eq!(actions_menu_selection(&app), Some(SessionAction::Delete));

    press_with(&mut app, KeyCode::Enter, KeyModifiers::empty());

    assert!(matches!(app.dialog_mode, DialogMode::ConfirmDelete { .. }));
}

#[test]
fn esc_closes_actions_menu() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc123.jsonl");
    let mut app = listed_app(&[&path]);
    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);

    let action = press_with(&mut app, KeyCode::Esc, KeyModifiers::empty());

    assert!(action.is_none());
    assert_eq!(app.dialog_mode, DialogMode::None);
}

#[test]
fn click_on_action_runs_it_and_click_outside_closes_menu() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc123.jsonl");
    let mut app = listed_app(&[&path]);
    let frame = Rect::new(0, 0, 120, 40);
    let menu = crate::tui::actions_menu::area(frame);

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    let resume = app.handle_actions_menu_click(menu.x + 3, menu.y + 1, frame);
    assert!(matches!(resume, Some(Action::Resume(_))));

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    let outside = app.handle_actions_menu_click(0, 0, frame);
    assert!(outside.is_none());
    assert_eq!(app.dialog_mode, DialogMode::None);
}

#[test]
fn directly_opened_session_its_agent_stores_offers_only_rename() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_codex_rollout(dir.path());
    let mut app = App::new_single_file_read(
        path,
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );
    app.store.allow_session_refreshes();

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    assert_eq!(actions_menu_selection(&app), Some(SessionAction::Rename));

    press_with(&mut app, KeyCode::Up, KeyModifiers::empty());
    let resume = press_with(&mut app, KeyCode::Char('r'), KeyModifiers::empty());

    assert!(resume.is_none());
    assert_eq!(actions_menu_selection(&app), Some(SessionAction::Rename));
    for action in [
        SessionAction::Resume,
        SessionAction::Fork,
        SessionAction::Delete,
    ] {
        assert!(!app.is_action_available(action), "{action:?}");
    }

    app.dialog_mode = DialogMode::None;
    press_with(&mut app, KeyCode::F(2), KeyModifiers::empty());
    assert!(matches!(app.dialog_mode, DialogMode::Rename { .. }));
}

#[test]
fn directly_opened_copy_offers_no_action_and_f2_doesnt_rename_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_codex_rollout(dir.path());
    let mut app = App::new_single_file_read(
        path,
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    assert!(matches!(
        app.dialog_mode,
        DialogMode::ActionsMenu { selected: None, .. }
    ));
    for action in SessionAction::ALL {
        assert!(!app.is_action_available(action), "{action:?}");
    }
    press_with(&mut app, KeyCode::Char('m'), KeyModifiers::empty());
    press_with(&mut app, KeyCode::Enter, KeyModifiers::empty());
    assert!(matches!(
        app.dialog_mode,
        DialogMode::ActionsMenu { selected: None, .. }
    ));

    press_with(&mut app, KeyCode::Esc, KeyModifiers::empty());
    press_with(&mut app, KeyCode::F(2), KeyModifiers::empty());
    assert_eq!(app.dialog_mode, DialogMode::None);
}

#[test]
fn ctrl_r_ctrl_f_and_ctrl_x_no_longer_resume_fork_or_delete() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc123.jsonl");
    let mut app = listed_app(&[&path]);

    let resume = press_with(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert!(!matches!(resume, Some(Action::Resume(_))));

    let fork = press_with(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
    assert!(fork.is_none());
    assert_eq!(app.dialog_mode, DialogMode::None);

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    assert!(!matches!(app.dialog_mode, DialogMode::ConfirmDelete { .. }));
}

#[test]
fn viewer_offers_actions_menu_and_rename_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("abc123.jsonl");
    let mut app = listed_app(&[&path]);
    app.enter_view_mode(80);

    press_with(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
    press_with(&mut app, KeyCode::Char('m'), KeyModifiers::empty());
    assert!(matches!(app.dialog_mode, DialogMode::Rename { .. }));

    app.dialog_mode = DialogMode::None;
    press_with(&mut app, KeyCode::F(2), KeyModifiers::empty());
    assert!(matches!(app.dialog_mode, DialogMode::Rename { .. }));
}
