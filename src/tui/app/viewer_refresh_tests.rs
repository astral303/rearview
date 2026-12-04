//! `Ctrl+R` in the viewer: the open session's refresh, and the viewer reading
//! the refreshed copy from the cache.

use super::claude_home::{ClaudeHome, app_reading, serve_list_refresh};
use super::commit_failure_tests::launched_app;
use super::refresh_tests::{refresh_found, run_session_refresh, serve_session_refresh};
use super::session_store::ReadCause;
use super::test_waits::ConnectionGate;
use super::viewer_render_tests::{
    Gate, Seen, advance_open_to_its_render, focused_call_id, gated_list, gated_worker, press_now,
};
use super::*;
use crate::clock::TestClock;
use crate::history::environment::test_support::test_environment;
use crate::history::{SessionChanges, Source, UpdatedSession};
use std::path::Path;

const VIEWPORT: usize = 10;

pub(super) fn user_line(text: &str) -> String {
    user_line_at(text, 0)
}

fn user_line_at(text: &str, second: usize) -> String {
    serde_json::json!({
        "type": "user",
        "timestamp": format!("2024-01-01T00:00:{second:02}Z"),
        "message": {"role": "user", "content": text}
    })
    .to_string()
}

pub(super) fn numbered(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|index| format!("message {index}")).collect()
}

pub(super) fn write_messages(path: &Path, texts: &[String]) {
    write_lines(path, texts.iter().map(|text| user_line(text)).collect());
}

/// `count` messages, message N sent at second N.
fn write_timed_messages(path: &Path, count: usize) {
    write_lines(
        path,
        (0..count)
            .map(|index| user_line_at(&format!("message {index}"), index))
            .collect(),
    );
}

pub(super) fn write_lines(path: &Path, lines: Vec<String>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// A sub-agent transcript of `turns` turns, all sent at `second`: the splice
/// places them after the parent's message sent then.
pub(super) fn write_subagent_turns(path: &Path, turns: usize, second: usize) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines: Vec<String> = (0..turns)
        .map(|index| user_line_at(&format!("sub-agent turn {index}"), second))
        .collect();
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// A run of two calls, each followed by its result.
pub(super) fn tool_run_lines() -> Vec<String> {
    [
        r#"{"type":"assistant","timestamp":"2024-01-01T00:00:01Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"one\ntwo\nthree\nfour\nfive\nsix"}}]}}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#,
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_2","name":"Read","input":{"file_path":"src/lib.rs"}}]}}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_2","content":"short"}]}}"#,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// The row of the transcript at `path`, parsed off the drawing thread, as
/// the background worker parses it.
fn row_from_file(path: &Path) -> Conversation {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        crate::history::parser::process_conversation_file(path, None, None)
            .unwrap()
            .unwrap()
    })
    .join()
    .unwrap()
}

/// The list holding `home`'s sessions, the first open in the viewer.
pub(super) fn viewer_on(home: &ClaudeHome) -> App {
    viewer_on_clock(home, Arc::new(TestClock::default()))
}

/// [`viewer_on`], on a `clock` the test moves.
pub(super) fn viewer_on_clock(home: &ClaudeHome, clock: Arc<TestClock>) -> App {
    viewer_in(home, home.environment_on(clock))
}

/// [`viewer_on`], loaded through `environment`.
pub(super) fn viewer_in(home: &ClaudeHome, environment: Environment) -> App {
    let mut app = app_reading(home.rows(&environment), environment);
    app.selected = Some(0);
    app.enter_view_mode(80);
    app
}

/// `Ctrl+R`, the session refresh it asks for, then the next frame's read of
/// the refreshed copy.
pub(super) fn press_refresh(app: &mut App) {
    request_refresh(app);
    assert!(test_waits::finish_pending_view_reload(app, VIEWPORT));
}

/// `Ctrl+R`, and the session refresh it asks for, run as the background
/// worker runs it.
pub(super) fn request_refresh(app: &mut App) {
    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    serve_session_refresh(app);
}

pub(super) fn view(app: &App) -> &ViewState {
    match app.app_mode() {
        AppMode::View(state) => state,
        AppMode::List => panic!("the viewer is closed"),
    }
}

pub(super) fn view_text(app: &App) -> String {
    view(app)
        .rendered_lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|(text, _)| text.as_str()))
        .collect()
}

fn top_row_text(app: &App) -> String {
    let state = view(app);
    state.rendered_lines[state.scroll_offset]
        .spans
        .iter()
        .map(|(text, _)| text.as_str())
        .collect()
}

fn status_text(app: &App) -> Option<&str> {
    app.status_message().map(|(message, _)| message.as_str())
}

#[test]
fn refresh_reads_on_next_frame_and_second_press_adds_no_read() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    write_messages(&path, &numbered(0..5));

    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);

    assert!(app.is_open_session_updating());
    assert!(!view_text(&app).contains("message 4"));
    serve_session_refresh(&mut app);
    assert!(
        !app.is_session_refresh_requested(),
        "the second press doesn't ask for a second refresh"
    );
    assert!(test_waits::finish_pending_view_reload(&mut app, VIEWPORT));
    assert!(view_text(&app).contains("message 4"));
    assert!(!test_waits::finish_pending_view_reload(&mut app, VIEWPORT));
}

#[test]
fn refresh_of_open_session_is_unavailable_while_one_is_requested() {
    let home = ClaudeHome::new();
    write_messages(&home.transcript("session"), &numbered(0..3));
    let mut app = viewer_on(&home);
    let before_press = app.availability(UserAction::RefreshSession);

    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);

    assert_eq!(before_press, ActionAvailability::Available);
    assert_eq!(
        app.availability(UserAction::RefreshSession),
        ActionAvailability::Unavailable,
        "a second press would do nothing"
    );
}

#[test]
fn reload_keeps_old_copy_under_updating_until_its_read_lands() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);
    write_messages(&path, &numbered(0..31));
    let gate = ConnectionGate::closed(app.environment.cache_base().path(), |thread| {
        thread.name() == Some("viewer-read")
    });

    request_refresh(&mut app);
    let waits_for_the_read = !app.complete_pending_view_refresh(Duration::ZERO);
    let old_copy_on_screen = !view_text(&app).contains("message 30");
    let status = app.open_session_status();
    app.handle_key(KeyCode::Char('j'), KeyModifiers::empty(), VIEWPORT);
    let scrolled = view(&app).scroll_offset;
    gate.open();
    let landed = test_waits::finish_pending_view_reload(&mut app, VIEWPORT);

    assert!(
        waits_for_the_read && old_copy_on_screen,
        "the viewer keeps the old copy while the reload's read runs"
    );
    assert_eq!(
        status,
        Some(OpenSessionStatus::Updating),
        "the viewer shows the session as updating until the read lands"
    );
    assert_eq!(scrolled, 1, "the old copy scrolls while the read runs");
    assert!(
        landed && view_text(&app).contains("message 30"),
        "the reload shows once its read lands"
    );
    assert_eq!(
        app.open_session_status(),
        None,
        "the viewer stops showing the session as updating"
    );
}

/// The first refresh's read opens the cache after the second refresh wrote
/// its copy, and reads that copy: the second refresh's row is the copy the
/// first read shows.
#[test]
fn refresh_finishing_during_a_read_that_returned_its_copy_doesnt_start_another_read() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);
    let gate = ConnectionGate::closed(app.environment.cache_base().path(), |thread| {
        thread.name() == Some("viewer-read")
    });

    write_messages(&path, &numbered(0..31));
    request_refresh(&mut app);
    write_messages(&path, &numbered(0..32));
    request_refresh(&mut app);
    let waits_for_the_first_read = !app.complete_pending_view_refresh(Duration::ZERO);
    gate.open();
    let first_shown = test_waits::finish_pending_view_reload(&mut app, VIEWPORT);

    assert!(
        waits_for_the_first_read,
        "the second refresh doesn't replace the read running"
    );
    assert!(
        first_shown && view_text(&app).contains("message 31"),
        "the first read shows the newest messages"
    );
    assert!(
        reads_and_renders_nothing(&app),
        "the second refresh's row shows without another read or render"
    );
    assert_eq!(
        app.open_session_status(),
        None,
        "the viewer stops showing the session as updating"
    );
}

#[test]
fn refresh_asked_for_before_leaving_viewer_doesnt_run_on_next_session() {
    let home = ClaudeHome::new();
    let first = home.transcript("first");
    write_timed_messages(&first, 3);
    let second = home.transcript("second");
    write_messages(&second, &numbered(10..12));
    let mut app = viewer_on(&home);
    let opened_first = view(&app).conversation_path.clone();

    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    app.handle_key(KeyCode::Esc, KeyModifiers::empty(), VIEWPORT);
    app.selected = app
        .filtered()
        .iter()
        .position(|&index| app.conversations()[index].path != opened_first);
    assert!(app.request_open());
    assert!(crate::tui::app::test_waits::finish_pending_open(
        &mut app, 80
    ));
    let next_session = view(&app).conversation_path.clone();
    serve_session_refresh(&mut app);

    assert_ne!(next_session, opened_first, "the next session opens");
    assert_eq!(
        view(&app).conversation_path,
        next_session,
        "the earlier session's refresh keeps the open session"
    );
    assert!(
        !test_waits::finish_pending_view_reload(&mut app, VIEWPORT),
        "the earlier session's refresh doesn't reload the next session's view"
    );
}

#[test]
fn leaving_viewer_with_q_drops_its_pending_reload() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);

    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    app.handle_key(KeyCode::Char('q'), KeyModifiers::empty(), VIEWPORT);
    serve_session_refresh(&mut app);

    assert!(matches!(app.app_mode(), AppMode::List));
    assert!(
        !test_waits::finish_pending_view_reload(&mut app, VIEWPORT),
        "a closed viewer doesn't draw a reload"
    );
}

/// True when neither a read of the open session for a reload nor a render
/// of its rows is pending.
fn reads_and_renders_nothing(app: &App) -> bool {
    app.pending_view_reload.is_none() && !app.is_view_render_pending()
}

#[test]
fn viewer_doesnt_read_or_render_after_refresh_of_unchanged_session() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    let mut lines = vec![user_line("intro")];
    lines.extend(tool_run_lines());
    lines.extend(numbered(0..30).iter().map(|text| user_line(text)));
    write_lines(&path, lines);
    let clock = Arc::new(TestClock::default());
    let mut app = viewer_on_clock(&home, clock.clone());
    app.handle_key(KeyCode::Char('J'), KeyModifiers::empty(), VIEWPORT);
    app.handle_key(KeyCode::Enter, KeyModifiers::empty(), VIEWPORT);
    test_waits::finish_view_render(&mut app, VIEWPORT);
    app.handle_key(KeyCode::Char('/'), KeyModifiers::empty(), VIEWPORT);
    for typed in "message 2".chars() {
        app.handle_key(KeyCode::Char(typed), KeyModifiers::empty(), VIEWPORT);
    }
    app.handle_key(KeyCode::Enter, KeyModifiers::empty(), VIEWPORT);
    test_waits::finish_view_search(&mut app);
    let (worker, gate) = gated_worker();
    app.viewer_render = Some(worker);
    let before = view(&app).clone();
    let header_before = header_line(&app);
    assert!(
        !before.expanded_tool_outputs.is_empty() && !before.search_stops.stops.is_empty(),
        "the view has an expanded output and search stops"
    );
    clock.advance(Duration::from_secs(2));

    request_refresh(&mut app);

    assert!(
        reads_and_renders_nothing(&app) && !gate.took_waiting_render(),
        "the refresh doesn't read the session or render its rows again"
    );
    let after = view(&app);
    assert!(
        Arc::ptr_eq(&after.rendered_lines, &before.rendered_lines),
        "the rows on screen stay"
    );
    assert_eq!(
        (after.scroll_offset, after.focus),
        (before.scroll_offset, before.focus),
        "the scroll position and the focus stay"
    );
    assert_eq!(
        after.expanded_tool_outputs, before.expanded_tool_outputs,
        "the expanded outputs stay"
    );
    assert_eq!(
        after.search_stops, before.search_stops,
        "the search stops and the current stop stay"
    );
    assert_eq!(header_line(&app), header_before, "the header stays");
    assert_eq!(
        view(&app).reload_rows_shown_at,
        Some(app.clock().now()),
        "the seconds of the updating status count from the refresh's end"
    );
    assert_eq!(
        app.open_session_status(),
        None,
        "the viewer stops showing the session as updating"
    );
    assert!(
        !app.is_session_refresh_requested(),
        "the refresh doesn't request another"
    );
}

/// Set the generation the cache gave its last write to `generation`, as a
/// rebuild numbering generations from 1 again leaves it.
fn set_last_generation(app: &App, generation: i64) {
    let database = app
        .environment
        .cache_base()
        .path()
        .join(crate::history::sqlite_cache::DATABASE_FILE_NAME);
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'last_generation'",
            [generation.to_string()],
        )
        .unwrap();
}

#[test]
fn refresh_whose_write_reuses_shown_generation_reads_and_shows_new_messages() {
    use crate::history::sqlite_cache::Publication;
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);
    let Publication::Published { generation } = view(&app).publication else {
        panic!("the open session's row is published");
    };
    set_last_generation(&app, generation - 1);
    write_messages(&path, &numbered(0..31));

    request_refresh(&mut app);
    let reloads = test_waits::finish_pending_view_reload(&mut app, VIEWPORT);

    assert_eq!(
        view(&app).publication,
        Publication::Published { generation },
        "the refresh's write reuses the shown copy's generation"
    );
    assert!(
        reloads && view_text(&app).contains("message 30"),
        "the viewer reads and shows the new message"
    );
}

#[test]
fn refresh_with_new_messages_after_unchanged_one_reads_and_shows_them() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);
    request_refresh(&mut app);
    assert!(
        reads_and_renders_nothing(&app),
        "the viewer doesn't read or render after a refresh of the unchanged session"
    );

    write_messages(&path, &numbered(0..31));
    press_refresh(&mut app);

    assert!(
        view_text(&app).contains("message 30"),
        "the refresh after an unchanged one shows the new message"
    );
}

#[test]
fn message_copy_asked_for_during_unchanged_refresh_runs_once_it_finishes() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);
    app.set_clipboard_writer_for_test(record_copy);
    let message_index = scroll_to_message(&mut app, "message 10");
    if let AppMode::View(state) = &mut app.app_mode {
        state.message_nav_active = true;
        state.focus = Some(Focus::message(message_index));
    }
    COPIED.with(|copied| copied.borrow_mut().clear());

    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    app.handle_key(KeyCode::Char('y'), KeyModifiers::empty(), VIEWPORT);
    let copied_before_refresh = COPIED.with(|copied| copied.borrow().clone());
    serve_session_refresh(&mut app);
    app.receive_view_render(VIEWPORT, Duration::ZERO);
    let copied = COPIED.with(|copied| copied.borrow().clone());

    assert!(
        copied_before_refresh.is_empty(),
        "the copy waits for the refresh: {copied_before_refresh:?}"
    );
    assert!(
        copied.len() == 1 && copied[0].contains("message 10"),
        "the copy runs on the next pass after a refresh of the unchanged session: {copied:?}"
    );
}

/// A session refresh writes the session's new messages while the list shows
/// it, and the open reads the copy that refresh wrote before the refresh's
/// outcome arrives.
#[test]
fn open_of_session_whose_pending_refresh_wrote_its_copy_renders_once() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let environment = home.environment_on(Arc::new(TestClock::default()));
    let mut app = app_reading(home.rows(&environment), environment);
    write_messages(&path, &numbered(0..5));
    app.record_next_step(&path, crate::history::NextStep::CacheInBackground);
    let outcome = run_session_refresh(&mut app);
    app.selected = Some(0);
    app.enter_view_mode(80);
    let opened_rows = Arc::clone(&view(&app).rendered_lines);

    app.finish_refresh(outcome);

    assert!(
        view_text(&app).contains("message 4"),
        "the open shows the copy the refresh wrote"
    );
    assert!(
        reads_and_renders_nothing(&app),
        "the refresh's outcome doesn't read or render that copy again"
    );
    assert!(
        Arc::ptr_eq(&view(&app).rendered_lines, &opened_rows),
        "the open's rows stay"
    );
    assert_eq!(
        app.open_session_status(),
        None,
        "the viewer stops showing the session as updating"
    );
}

/// The open's render let through `gate`, then the viewer once it shows.
fn finish_open_through(app: &mut App, gate: &Gate) {
    gate.let_one_through();
    assert!(test_waits::finish_pending_open(app, 80));
}

#[test]
fn refresh_of_unchanged_session_finishing_during_opens_render_doesnt_render_again() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let (mut app, gate) = gated_list(&home, Arc::new(TestClock::default()));
    write_messages(&path, &numbered(0..5));
    app.record_next_step(&path, crate::history::NextStep::CacheInBackground);
    let outcome = run_session_refresh(&mut app);
    assert!(app.request_open());
    advance_open_to_its_render(&mut app);
    gate.next_render();

    app.finish_refresh(outcome);
    finish_open_through(&mut app, &gate);

    assert!(
        view_text(&app).contains("message 4"),
        "the open shows the copy the refresh wrote"
    );
    assert!(
        reads_and_renders_nothing(&app) && !gate.took_waiting_render(),
        "the refresh's outcome doesn't read or render that copy again"
    );
    assert_eq!(
        app.open_session_status(),
        None,
        "the viewer doesn't show the session as updating"
    );
}

#[test]
fn refresh_of_session_with_new_messages_finishing_during_opens_render_shows_them_after() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let (mut app, gate) = gated_list(&home, Arc::new(TestClock::default()));
    assert!(app.request_open());
    advance_open_to_its_render(&mut app);
    gate.next_render();

    write_messages(&path, &numbered(0..5));
    app.record_next_step(&path, crate::history::NextStep::CacheInBackground);
    serve_session_refresh(&mut app);
    finish_open_through(&mut app, &gate);
    let opened = view_text(&app);
    assert!(
        app.complete_pending_view_refresh(test_waits::VIEWER_READ_LANDS),
        "the viewer reads the refreshed copy once the open shows"
    );
    gate.next_render();
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);

    assert!(
        opened.contains("message 2") && !opened.contains("message 4"),
        "the open shows the copy it read: {opened}"
    );
    assert!(
        view_text(&app).contains("message 4"),
        "the newest messages show after the open"
    );
}

#[test]
fn open_of_session_gone_during_its_render_ends_on_list_and_next_open_shows_its_session() {
    let home = ClaudeHome::new();
    let gone = home.transcript("gone");
    write_messages(&gone, &numbered(0..3));
    let kept = home.transcript("kept");
    write_messages(&kept, &numbered(10..12));
    let (mut app, gate) = gated_list(&home, Arc::new(TestClock::default()));
    app.selected = app
        .filtered()
        .iter()
        .position(|&index| app.conversations()[index].path == gone);
    assert!(app.request_open());
    advance_open_to_its_render(&mut app);
    gate.next_render();

    std::fs::remove_file(&gone).unwrap();
    app.record_next_step(&gone, crate::history::NextStep::CacheInBackground);
    serve_session_refresh(&mut app);
    finish_open_through(&mut app, &gate);

    assert!(
        matches!(app.app_mode(), AppMode::List),
        "the open of the gone session ends on the list"
    );
    assert_eq!(status_text(&app), Some("Session not found"));
    app.apply_finished_refresh();
    app.selected = Some(0);
    assert!(app.request_open());
    advance_open_to_its_render(&mut app);
    gate.next_render();
    finish_open_through(&mut app, &gate);
    assert_eq!(
        view(&app).conversation_path,
        kept,
        "the next open shows its own session"
    );
    assert!(
        view_text(&app).contains("message 10"),
        "the next open shows its session's messages"
    );
}

/// The messages the last refresh added below a reader at the bottom, as the
/// new-messages badge shows them.
pub(super) fn arrived_below(app: &App) -> Option<usize> {
    view(app).count_highlight?.arrived_below
}

#[test]
fn at_bottom_refresh_shows_new_messages_and_counts_them_for_badge() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);
    app.handle_key(KeyCode::End, KeyModifiers::empty(), VIEWPORT);

    write_messages(&path, &numbered(0..32));
    press_refresh(&mut app);

    assert!(view_text(&app).contains("message 31"));
    let state = view(&app);
    assert_eq!(state.scroll_offset, state.total_lines - VIEWPORT);
    assert_eq!(arrived_below(&app), Some(2));
    assert_eq!(status_text(&app), None);
}

#[test]
fn at_bottom_refresh_that_finds_nothing_new_reports_nothing() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);
    app.handle_key(KeyCode::End, KeyModifiers::empty(), VIEWPORT);

    append_blank_line(&path);
    press_refresh(&mut app);

    assert_eq!(view(&app).count_highlight, None);
    assert_eq!(arrived_below(&app), None);
    assert_eq!(status_text(&app), None);
}

/// Append a blank line to the transcript at `path`: the session keeps its
/// messages, and a refresh writes a new copy of it.
fn append_blank_line(path: &Path) {
    let mut transcript = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    std::io::Write::write_all(&mut transcript, b"\n").unwrap();
}

#[test]
fn scrolled_up_refresh_with_new_messages_highlights_only_count() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);
    scroll_to_message(&mut app, "message 10");

    write_messages(&path, &numbered(0..32));
    press_refresh(&mut app);

    assert!(view_text(&app).contains("message 31"));
    assert!(view(&app).count_highlight.is_some());
    assert_eq!(arrived_below(&app), None);
    assert_eq!(status_text(&app), None);
}

/// Scroll so the message holding `text` is the top row; returns that
/// message's index.
pub(super) fn scroll_to_message(app: &mut App, text: &str) -> usize {
    let AppMode::View(state) = &mut app.app_mode else {
        panic!("the viewer is closed");
    };
    let message = state
        .message_ranges
        .iter()
        .position(|range| {
            state.rendered_lines[range.rows()].iter().any(|line| {
                let row: String = line.spans.iter().map(|(text, _)| text.as_str()).collect();
                row.contains(text)
            })
        })
        .unwrap();
    state.scroll_offset = state.message_ranges[message].start_line;
    message
}

thread_local! {
    static COPIED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn record_copy(text: &str) -> Result<ClipboardDestination, String> {
    COPIED.with(|copied| copied.borrow_mut().push(text.to_owned()));
    Ok(ClipboardDestination::System)
}

#[test]
fn message_copy_copies_message_on_screen_after_file_grew() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    let subagent = home.project().join("session/subagents/agent-x.jsonl");
    write_timed_messages(&path, 30);
    write_subagent_turns(&subagent, 1, 5);
    let mut app = viewer_on(&home);
    app.set_clipboard_writer_for_test(record_copy);
    let message_index = scroll_to_message(&mut app, "message 10");
    if let AppMode::View(state) = &mut app.app_mode {
        state.message_nav_active = true;
        state.focus = Some(Focus::message(message_index));
    }

    // Not read again: the copy must not copy whatever now sits at its place.
    write_subagent_turns(&subagent, 3, 5);
    COPIED.with(|copied| copied.borrow_mut().clear());
    app.handle_key(KeyCode::Char('y'), KeyModifiers::empty(), VIEWPORT);

    let copied = COPIED.with(|copied| copied.borrow().clone());
    assert_eq!(copied.len(), 1, "{copied:?}");
    assert!(copied[0].contains("message 10"), "{copied:?}");
}

/// The export menu's plain-text option.
const PLAIN_EXPORT_OPTION: usize = 1;

#[test]
fn deferred_export_still_out_of_date_after_its_refresh_reports_failed_read() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    app.set_clipboard_writer_for_test(record_copy);
    COPIED.with(|copied| copied.borrow_mut().clear());
    write_messages(&path, &numbered(0..5));
    home.refuse_project();

    app.perform_export(PLAIN_EXPORT_OPTION, true);
    serve_session_refresh(&mut app);

    let copied = COPIED.with(|copied| copied.borrow().clone());
    assert!(
        copied.is_empty(),
        "the export doesn't copy the out-of-date copy: {copied:?}"
    );
    assert_eq!(
        status_text(&app),
        Some("Refresh failed: the session could not be read")
    );
}

/// A message copy asked for while a refresh's read runs waits for that read
/// even when a newer refresh fails to read the session, then copies the
/// message from what the read shows once no refresh is pending.
#[test]
fn message_copy_during_read_waits_for_it_though_newer_refresh_fails() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    app.set_clipboard_writer_for_test(record_copy);
    let message_index = scroll_to_message(&mut app, "message 1");
    if let AppMode::View(state) = &mut app.app_mode {
        state.message_nav_active = true;
        state.focus = Some(Focus::message(message_index));
    }
    COPIED.with(|copied| copied.borrow_mut().clear());
    let gate = ConnectionGate::closed(app.environment.cache_base().path(), |thread| {
        thread.name() == Some("viewer-read")
    });
    write_messages(&path, &numbered(0..5));
    request_refresh(&mut app);
    assert!(
        !app.complete_pending_view_refresh(Duration::ZERO),
        "the first refresh's read runs"
    );
    write_messages(&path, &numbered(0..7));
    home.refuse_project();

    app.handle_key(KeyCode::Char('y'), KeyModifiers::empty(), VIEWPORT);
    request_refresh(&mut app);
    let copied_during_read = COPIED.with(|copied| copied.borrow().clone());
    gate.open();
    let landed = test_waits::finish_pending_view_reload(&mut app, VIEWPORT);
    // The read found its copy older than the file and asked for a refresh;
    // that refresh fails as the newer one did.
    serve_session_refresh(&mut app);
    let copied = COPIED.with(|copied| copied.borrow().clone());

    assert!(
        copied_during_read.is_empty(),
        "the copy waits for the running read: {copied_during_read:?}"
    );
    assert!(landed, "the first refresh's read lands");
    assert!(
        copied.len() == 1 && copied[0].contains("message 1"),
        "the copy runs once the read lands: {copied:?}"
    );
}

/// The export menu's JSONL option.
const JSONL_EXPORT_OPTION: usize = 3;

#[test]
fn jsonl_export_of_out_of_date_session_copies_transcript_at_once() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    app.set_clipboard_writer_for_test(record_copy);
    COPIED.with(|copied| copied.borrow_mut().clear());
    write_messages(&path, &numbered(0..5));
    app.record_next_step(&path, crate::history::NextStep::CacheInBackground);

    app.perform_export(JSONL_EXPORT_OPTION, true);

    let copied = COPIED.with(|copied| copied.borrow().clone());
    assert_eq!(
        copied,
        [std::fs::read_to_string(&path).unwrap()],
        "the JSONL export copies the transcript before the session's refresh"
    );
}

#[test]
fn scrolled_up_refresh_keeps_same_message_at_top() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    let subagent = home.project().join("session/subagents/agent-x.jsonl");
    write_timed_messages(&path, 30);
    write_subagent_turns(&subagent, 1, 5);
    let mut app = viewer_on(&home);
    scroll_to_message(&mut app, "message 10");
    assert!(top_row_text(&app).contains("message 10"));

    // The sub-agent's new turns splice in after message 5, above the reader.
    write_subagent_turns(&subagent, 3, 5);
    press_refresh(&mut app);

    assert!(top_row_text(&app).contains("message 10"));
}

#[test]
fn expanded_run_stays_expanded_when_sub_agent_turns_splice_in_above_it() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    let subagent = home.project().join("session/subagents/agent-x.jsonl");
    let mut lines = vec![user_line("intro")];
    lines.extend(tool_run_lines());
    lines.push(user_line("outro"));
    write_lines(&path, lines);
    write_subagent_turns(&subagent, 1, 0);
    let mut app = viewer_on(&home);
    app.handle_key(KeyCode::Char('J'), KeyModifiers::empty(), VIEWPORT);
    app.handle_key(KeyCode::Enter, KeyModifiers::empty(), VIEWPORT);
    test_waits::finish_view_render(&mut app, VIEWPORT);
    let expanded = view(&app).expanded_tool_outputs.clone();
    assert!(!expanded.is_empty());
    assert!(view_text(&app).contains("src/lib.rs"));

    write_subagent_turns(&subagent, 3, 0);
    press_refresh(&mut app);

    assert_eq!(view(&app).expanded_tool_outputs.len(), expanded.len());
    assert_ne!(view(&app).expanded_tool_outputs, expanded);
    assert!(view_text(&app).contains("src/lib.rs"));
}

#[test]
fn refresh_updates_sessions_row_in_list() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    let before = app.conversations()[0].message_count;

    write_messages(&path, &numbered(0..5));
    press_refresh(&mut app);
    app.handle_key(KeyCode::Esc, KeyModifiers::empty(), VIEWPORT);
    app.apply_finished_refresh();

    assert_eq!(app.conversations()[0].message_count, before + 2);
}

#[test]
fn deleted_session_returns_to_list() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);

    std::fs::remove_file(&path).unwrap();
    request_refresh(&mut app);

    assert!(matches!(app.app_mode(), AppMode::List));
    assert!(app.conversations().is_empty());
    assert_eq!(status_text(&app), Some("Session not found"));
}

#[test]
fn failed_read_keeps_view() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    home.refuse(home.project().parent().unwrap());

    request_refresh(&mut app);

    assert!(view_text(&app).contains("message 2"));
    assert_eq!(
        status_text(&app),
        Some("Refresh failed: the session could not be read")
    );
}

/// A launch caches the session, then its directory stops listing and its
/// transcript grows: no refresh can bring the copy up to date.
#[test]
fn changed_session_under_unreadable_directory_reports_failed_refresh_once() {
    let home = ClaudeHome::new();
    let cache = super::claude_home::admitted_cache();
    let hidden = home.write_in("-tmp-unreadable", "hidden", 20, &["the hidden question"]);
    let environment = home.environment_with_cache(
        cache.path(),
        crate::history::ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    );
    let mut app = launched_app(&environment, crate::history::RefreshOptions::default());
    home.refuse(hidden.parent().unwrap());
    home.append(&hidden, 30, "the newest question");
    app.selected = Some(0);
    app.enter_view_mode(80);

    let mut refreshes = 0;
    for _ in 0..4 {
        if app.is_session_refresh_requested() {
            serve_session_refresh(&mut app);
            refreshes += 1;
        }
        test_waits::finish_pending_view_reload(&mut app, VIEWPORT);
    }

    assert_eq!(
        refreshes, 1,
        "the viewer doesn't request another refresh after one returns the older copy"
    );
    assert!(
        view_text(&app).contains("the hidden question"),
        "the viewer keeps the cached copy"
    );
    assert_eq!(
        status_text(&app),
        Some("Refresh failed: the session could not be read")
    );
}

/// A launch caches both sessions, then the directory of one stops listing.
#[test]
fn cached_session_under_unreadable_directory_stays_listed_and_opens_in_viewer() {
    let home = ClaudeHome::new();
    let cache = super::claude_home::admitted_cache();
    let hidden = home.write_in("-tmp-unreadable", "hidden", 20, &["the hidden question"]);
    home.write("listed", 10, &["the listed question"]);
    let environment = home.environment_with_cache(
        cache.path(),
        crate::history::ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    );
    let options = crate::history::RefreshOptions::default();
    drop(launched_app(&environment, options));
    home.refuse(hidden.parent().unwrap());
    let names = |app: &App| -> Vec<String> {
        app.filtered()
            .iter()
            .map(|&index| app.conversations()[index].session_id.clone())
            .collect()
    };

    let mut app = launched_app(&environment, options);
    assert_eq!(
        names(&app),
        ["hidden", "listed"],
        "the launch lists the cached session under the unreadable directory"
    );
    serve_list_refresh(&mut app, TimeFilter::default());
    assert_eq!(
        names(&app),
        ["hidden", "listed"],
        "a list refresh keeps the cached session under the unreadable directory"
    );
    app.selected = Some(0);
    app.enter_view_mode(80);
    assert!(
        view_text(&app).contains("the hidden question"),
        "the viewer shows the cached copy"
    );
    request_refresh(&mut app);

    assert!(
        view_text(&app).contains("the hidden question"),
        "the viewer's refresh keeps the cached copy"
    );
    assert_eq!(
        status_text(&app),
        None,
        "the viewer's refresh reads the cached copy without reporting a failure"
    );
}

#[test]
fn refresh_that_adds_messages_highlights_count_for_three_seconds() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let clock = Arc::new(TestClock::default());
    let mut app = viewer_on_clock(&home, clock.clone());
    scroll_to_message(&mut app, "message 10");

    write_messages(&path, &numbered(0..32));
    press_refresh(&mut app);

    assert_eq!(
        app.count_highlight_remaining(),
        Some(Duration::from_secs(3))
    );
    clock.advance(Duration::from_millis(3001));
    assert_eq!(app.count_highlight_remaining(), None);
}

#[test]
fn refresh_that_adds_nothing_doesnt_highlight_count() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let mut app = viewer_on(&home);

    append_blank_line(&path);
    press_refresh(&mut app);

    assert_eq!(app.count_highlight_remaining(), None);
}

/// Two seconds pass on `clock`: one second of the current highlight is left.
fn two_seconds_pass(clock: &TestClock, app: &App) {
    clock.advance(Duration::from_secs(2));
    assert_eq!(
        app.count_highlight_remaining(),
        Some(Duration::from_secs(1))
    );
}

#[test]
fn second_count_change_restarts_highlight_from_that_refresh() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let clock = Arc::new(TestClock::default());
    let mut app = viewer_on_clock(&home, clock.clone());
    scroll_to_message(&mut app, "message 10");
    write_messages(&path, &numbered(0..31));
    press_refresh(&mut app);

    two_seconds_pass(&clock, &app);
    write_messages(&path, &numbered(0..32));
    press_refresh(&mut app);

    assert_eq!(
        app.count_highlight_remaining(),
        Some(Duration::from_secs(3)),
        "the second change restarts the three seconds"
    );
}

#[test]
fn second_refresh_at_bottom_shows_its_own_count_of_new_messages() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let clock = Arc::new(TestClock::default());
    let mut app = viewer_on_clock(&home, clock.clone());
    app.handle_key(KeyCode::End, KeyModifiers::empty(), VIEWPORT);
    write_messages(&path, &numbered(0..32));
    press_refresh(&mut app);
    assert_eq!(arrived_below(&app), Some(2));

    two_seconds_pass(&clock, &app);
    write_messages(&path, &numbered(0..33));
    press_refresh(&mut app);

    assert_eq!(arrived_below(&app), Some(1), "not a running total");
    assert_eq!(
        app.count_highlight_remaining(),
        Some(Duration::from_secs(3))
    );
}

#[test]
fn list_refresh_applied_later_doesnt_undo_viewer_refresh() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    let read_by_the_list_refresh = app.conversations()[0].clone();
    app.begin_refresh().unwrap();

    write_messages(&path, &numbered(0..5));
    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    app.handle_key(KeyCode::Esc, KeyModifiers::empty(), VIEWPORT);
    app.finish_refresh(refresh_found(SessionChanges {
        updated: vec![UpdatedSession {
            row: read_by_the_list_refresh,
            replaces_listed_row: true,
            next: crate::history::NextStep::Settled,
        }],
        ..Default::default()
    }));
    serve_session_refresh(&mut app);

    assert_eq!(
        app.conversations()[0].message_count,
        row_from_file(&path).message_count
    );
}

#[test]
fn list_refresh_finishing_in_viewer_requests_open_sessions_refresh_at_once() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    let read_from_an_older_copy = app.conversations()[0].clone();
    app.begin_refresh().unwrap();

    app.finish_refresh(refresh_found(SessionChanges {
        updated: vec![UpdatedSession {
            row: read_from_an_older_copy,
            replaces_listed_row: true,
            next: crate::history::NextStep::CacheInBackground,
        }],
        ..Default::default()
    }));

    assert!(
        app.is_open_session_updating(),
        "the open session's refresh doesn't wait for the viewer to close"
    );
}

#[test]
fn rename_in_viewer_acts_on_row_its_finished_refresh_read() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    write_messages(&path, &numbered(0..5));
    press_refresh(&mut app);

    app.handle_key(KeyCode::F(2), KeyModifiers::NONE, VIEWPORT);
    assert!(
        matches!(app.dialog_mode, DialogMode::Rename { .. }),
        "the rename key opens the name box behind a finished refresh"
    );
    for typed in "Renamed".chars() {
        app.handle_key(KeyCode::Char(typed), KeyModifiers::NONE, VIEWPORT);
    }
    app.handle_key(KeyCode::Enter, KeyModifiers::NONE, VIEWPORT);
    super::refresh_tests::serve_list_change(&mut app);
    app.handle_key(KeyCode::Esc, KeyModifiers::NONE, VIEWPORT);
    app.apply_finished_refresh();

    assert_eq!(
        app.conversations()[0].custom_title.as_deref(),
        Some("Renamed"),
        "the refresh read before the rename keeps the renamed row"
    );
}

#[test]
fn copy_out_of_date_again_on_next_frame_requests_another_refresh() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = viewer_on(&home);
    write_messages(&path, &numbered(0..5));
    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    let outcome = run_session_refresh(&mut app);
    // Write after the refresh stores its copy, before `finish_refresh` starts
    // the viewer's read of that copy.
    write_messages(&path, &numbered(0..7));
    app.finish_refresh(outcome);

    assert!(test_waits::finish_pending_view_reload(&mut app, VIEWPORT));

    assert!(
        app.is_open_session_updating(),
        "the next frame requests a refresh after reading an out-of-date copy"
    );
}

/// `Ctrl+R` on a file opened directly outside every provider's session
/// roots, the background worker's read of it, then the next frame showing
/// that read.
pub(super) fn press_refresh_outside_every_root(app: &mut App) {
    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    app.serve_direct_file_read();
    test_waits::finish_pending_view_reload(app, VIEWPORT);
}

/// The file at `path` opened directly in an environment without any
/// provider's storage, so it lies outside every session root.
pub(super) fn opened_outside_every_root(path: &Path) -> App {
    let mut app = App::new_single_file_read(
        path.to_path_buf(),
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );
    app.check_view_resize(80);
    test_waits::finish_view_render(&mut app, VIEWPORT);
    app
}

#[test]
fn refresh_reads_directly_opened_file_again() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = opened_outside_every_root(&path);

    write_messages(&path, &numbered(0..5));
    press_refresh_outside_every_root(&mut app);

    assert!(view_text(&app).contains("message 4"));
    assert_eq!(app.conversations()[0].message_count, 5);
}

/// A session holding only its header doesn't list a row; a refresh once it holds
/// its conversation shows its sub-agents.
#[test]
fn directly_opened_file_holding_only_its_header_shows_its_sub_agents_after_refresh() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/omp");
    let session = std::fs::read_to_string(fixtures.join("v3.jsonl")).unwrap();
    let title_slot_and_header: Vec<&str> = session.lines().take(2).collect();
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let path = project.join("session.jsonl");
    std::fs::write(&path, title_slot_and_header.join("\n") + "\n").unwrap();
    let subagent = project.join("session").join("worker.jsonl");
    std::fs::create_dir_all(subagent.parent().unwrap()).unwrap();
    std::fs::copy(fixtures.join("subagent.jsonl"), &subagent).unwrap();
    let omp: &'static dyn crate::history::provider::SessionStorage =
        Box::leak(Box::new(crate::history::provider::RootedStorage {
            inner: Source::Omp.provider().storage(),
            root: crate::history::provider::SessionRoot::new(directory.path()).in_agent_tree(),
        }));
    let mut app = App::new_single_file_read(
        path.clone(),
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        test_environment(vec![omp], None),
    );
    app.check_view_resize(80);
    test_waits::finish_view_render(&mut app, VIEWPORT);

    std::fs::write(&path, session).unwrap();
    press_refresh(&mut app);

    let row = &app.conversations()[0];
    assert_eq!(row.subagents, vec![subagent]);
    assert_eq!(
        view(&app).publication,
        row.publication,
        "the view reads the refreshed row's copy"
    );
}

/// The event loop for a directly opened file waits `idle_wait`, the same rule
/// as the list's loop.
#[test]
fn directly_opened_file_waits_only_until_its_count_highlight_ends() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = opened_outside_every_root(&path);
    assert_eq!(app.idle_wait(), Duration::from_secs(3600));

    write_messages(&path, &numbered(0..5));
    press_refresh_outside_every_root(&mut app);

    assert_eq!(app.idle_wait(), Duration::from_secs(3));
}

/// Session `a` of `home`, titled `Named session`, cached by a load of its
/// root through the returned environment. Returns its transcript.
pub(super) fn cached_titled_session(home: &ClaudeHome) -> (PathBuf, Environment) {
    let transcript = home.write("a", 5, &["a question"]);
    let title = r#"{"type":"custom-title","customTitle":"Named session","sessionId":"a"}"#;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap();
    std::io::Write::write_all(&mut file, format!("{title}\n").as_bytes()).unwrap();
    let environment = home.environment();
    home.rows(&environment);
    (transcript, environment)
}

/// The spellings of `transcript` a user may type: discovery's, one through a
/// `..` component, and its canonical path when that differs from discovery's
/// (on Windows the verbatim `\\?\` form).
#[allow(clippy::disallowed_methods)]
fn typed_spellings(transcript: &Path) -> Vec<PathBuf> {
    let project = transcript.parent().unwrap();
    let mut spellings = vec![
        transcript.to_path_buf(),
        project
            .join("..")
            .join(project.file_name().unwrap())
            .join(transcript.file_name().unwrap()),
    ];
    let canonical = std::fs::canonicalize(transcript).unwrap();
    if canonical != transcript {
        spellings.push(canonical);
    }
    spellings
}

/// The file at `typed` opened directly in `environment`, its read shown.
pub(super) fn opened_directly_as(typed: &Path, environment: Environment) -> App {
    let file = DirectFile::canonicalise(typed.to_path_buf(), environment.canonicaliser()).unwrap();
    let mut app = App::new_single_file(
        file,
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        environment,
    );
    app.serve_direct_file_read();
    test_waits::finish_pending_view_reload(&mut app, VIEWPORT);
    app.check_view_resize(80);
    test_waits::finish_view_render(&mut app, VIEWPORT);
    app
}

/// The viewer header's first line, as the frame draws it.
fn header_line(app: &App) -> String {
    header_rows(app, 1)
}

/// The frame's first `rows` rows, as it draws them, one line each.
fn header_rows(app: &App, rows: u16) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, VIEWPORT as u16)).unwrap();
    terminal
        .draw(|frame| crate::tui::ui::render(frame, app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..rows)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn cached_session_opened_directly_shows_its_header_whatever_spelling() {
    let home = ClaudeHome::new();
    let (transcript, environment) = cached_titled_session(&home);
    let opened_from_list = viewer_on(&home);
    let expected = header_line(&opened_from_list);
    assert!(
        expected.contains("Named session"),
        "the header of the session opened from the list shows its title: {expected:?}"
    );

    for typed in typed_spellings(&transcript) {
        let app = opened_directly_as(&typed, environment.clone());

        assert_eq!(
            header_line(&app),
            expected,
            "the header shows the session's title, project and dates, opened as {typed:?}"
        );
    }
}

#[test]
fn refresh_of_cached_session_opened_directly_updates_viewer_whatever_spelling() {
    let home = ClaudeHome::new();
    let (transcript, environment) = cached_titled_session(&home);

    for (index, typed) in typed_spellings(&transcript).iter().enumerate() {
        let mut app = opened_directly_as(typed, environment.clone());
        let follow_up = format!("follow-up {index}");
        home.append(&transcript, 6 + index as u32, &follow_up);
        let messages = 2 + index;

        press_refresh(&mut app);

        assert!(
            view_text(&app).contains(&follow_up),
            "the viewer shows the refreshed message, opened as {typed:?}"
        );
        let counts: Vec<usize> = app
            .conversations()
            .iter()
            .map(|row| row.message_count)
            .collect();
        assert_eq!(
            counts,
            vec![messages],
            "the list's one row is the refreshed session, opened as {typed:?}"
        );
        assert!(
            header_line(&app).contains(&format!("{messages} messages")),
            "the header shows the refreshed message count, opened as {typed:?}"
        );
    }
}

/// The app viewing session `a` of `home`. Its unpublished row expects a
/// sub-agent missing from the cached copy: `a`'s parent transcript is
/// unchanged since the copy was written, and the write that adds the
/// sub-agent has not committed.
fn viewer_over_unwritten_subagent(home: &ClaudeHome) -> App {
    let environment = home.environment();
    let transcript = home.write("a", 5, &["first question"]);
    let mut rows = home.rows(&environment);
    let subagent = home.write_subagent(&transcript, "worker", 6, &["sub-agent turn"]);
    rows[0].subagents = vec![subagent.clone()];
    rows[0].publication = crate::history::sqlite_cache::Publication::Unpublished {
        discovered: vec![subagent],
    };
    let mut app = app_reading(rows, environment);
    app.selected = Some(0);
    app.enter_view_mode(80);
    app
}

#[test]
fn viewer_over_copy_lacking_the_rows_sub_agent_shows_updating() {
    let home = ClaudeHome::new();

    let app = viewer_over_unwritten_subagent(&home);

    assert!(
        view_text(&app).contains("first question"),
        "the viewer shows the copy from before the sub-agent"
    );
    assert_eq!(
        app.open_session_status(),
        Some(OpenSessionStatus::Updating),
        "the copy lacks the row's sub-agent, so the viewer shows it as out of date"
    );
}

/// Another rearview publishes a copy of session `a` with a sub-agent its
/// listed row lacks: the viewer and the export read that copy as current.
#[test]
fn viewer_and_export_over_copy_newer_than_the_row_read_it_as_current() {
    let home = ClaudeHome::new();
    let environment = home.environment();
    let transcript = home.write("a", 5, &["first question"]);
    let rows = home.rows(&environment);
    home.write_subagent(&transcript, "worker", 6, &["sub-agent turn"]);
    home.append(&transcript, 7, "a follow-up");
    home.rows(&home.environment());
    let mut app = app_reading(rows, environment);
    app.selected = Some(0);
    app.enter_view_mode(80);

    assert!(
        view_text(&app).contains("a follow-up"),
        "the viewer shows the newer copy"
    );
    assert_eq!(
        app.open_session_status(),
        None,
        "the viewer doesn't mark the newer copy as out of date"
    );
    assert_eq!(app.conversations()[0].message_count, 1);
    assert!(
        header_line(&app).contains("3 messages"),
        "the header counts the newer copy's follow-up and sub-agent turn: {}",
        header_line(&app)
    );
    assert!(
        app.current_export_entries(ReadCause::UserAction).is_some(),
        "the export reads the newer copy as current"
    );
}

/// Another rearview publishes a copy of session `a` with a message its
/// listed row lacks and the row's sub-agents: the viewer's header shows the
/// copy's catalogue row.
#[test]
fn viewer_over_newer_copy_with_the_rows_sub_agents_shows_the_copys_header() {
    let home = ClaudeHome::new();
    let environment = home.environment();
    let transcript = home.write("a", 5, &["first question"]);
    let rows = home.rows(&environment);
    home.append(&transcript, 6, "a follow-up");
    home.rows(&home.environment());
    let mut app = app_reading(rows, environment);
    app.selected = Some(0);
    app.enter_view_mode(80);

    assert!(
        view_text(&app).contains("a follow-up"),
        "the viewer shows the newer copy"
    );
    assert_eq!(app.conversations()[0].message_count, 1);
    assert!(
        header_line(&app).contains("2 messages"),
        "the header counts the newer copy's follow-up: {}",
        header_line(&app)
    );
}

/// `Ctrl+R` over session `a`, whose transcript gained a summary too long
/// for the header's first line: the layout gives the header the line the
/// summary is drawn on.
#[test]
fn viewer_refresh_that_adds_a_long_summary_lays_out_its_header_line() {
    let home = ClaudeHome::new();
    let transcript = home.write("a", 5, &["first question"]);
    let mut app = viewer_on(&home);
    let summary = "a summary long enough to need the header's second line ".repeat(3);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap();
    std::io::Write::write_all(
        &mut file,
        format!(
            "{}\n",
            serde_json::json!({"type": "summary", "summary": summary, "leafUuid": "leaf"})
        )
        .as_bytes(),
    )
    .unwrap();
    drop(file);

    press_refresh(&mut app);

    let area = ratatui::layout::Rect::new(0, 0, 100, VIEWPORT as u16);
    let layout = crate::tui::ui::view_layout_rects(area, &app, view(&app));
    assert_eq!(
        layout.header.height, 3,
        "the header's height with the summary on its own line"
    );
    assert!(
        header_rows(&app, 3).contains("a summary long enough"),
        "the header draws the summary: {}",
        header_rows(&app, 3)
    );
}

/// `Ctrl+R` over session `a`, whose transcript was rewritten, so the
/// refresh reads it whole, and whose write fails: the viewer keeps the
/// older copy, its header counts that copy's messages, not the parse's, and
/// the status names the failure.
#[test]
fn viewer_refresh_whose_whole_write_fails_shows_older_copys_header() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["first question"]);
    let mut app = viewer_on(&home);
    home.write("a", 5, &["rewritten question", "another question"]);
    let _failing = crate::history::sqlite_cache::connection::test_hooks::fail_the_first_data_commit(
        app.environment.cache_base().path(),
        || {},
    );

    request_refresh(&mut app);

    assert!(
        !test_waits::finish_pending_view_reload(&mut app, VIEWPORT),
        "the viewer doesn't reload a refresh whose write failed"
    );
    assert!(
        status_text(&app).is_some_and(|status| status.starts_with("Refresh failed: ")),
        "the status names the failed refresh: {:?}",
        status_text(&app)
    );
    assert!(
        view_text(&app).contains("first question"),
        "the viewer shows the older copy: {}",
        view_text(&app)
    );
    assert!(
        header_line(&app).contains("1 message"),
        "the header counts the older copy's messages: {}",
        header_line(&app)
    );
}

/// `Ctrl+R` in the viewer over session `a`, whose transcript gained a
/// message: the header counts the refreshed row's messages, though the
/// list's row stays as it was until the viewer closes.
#[test]
fn viewer_refresh_shows_refreshed_rows_header() {
    let home = ClaudeHome::new();
    let environment = home.environment();
    let transcript = home.write("a", 5, &["first question"]);
    let rows = home.rows(&environment);
    let mut app = app_reading(rows, environment);
    app.selected = Some(0);
    app.enter_view_mode(80);
    home.append(&transcript, 6, "a follow-up");

    press_refresh(&mut app);

    assert!(view_text(&app).contains("a follow-up"));
    assert_eq!(app.conversations()[0].message_count, 1);
    assert!(
        header_line(&app).contains("2 messages"),
        "the header counts the refreshed row's messages: {}",
        header_line(&app)
    );
}

#[test]
fn export_over_copy_lacking_the_rows_sub_agent_is_not_current() {
    let home = ClaudeHome::new();
    let mut app = viewer_over_unwritten_subagent(&home);

    assert!(
        app.current_export_entries(ReadCause::UserAction).is_none(),
        "the export doesn't present the older copy as current"
    );
}

/// The TUI load of three sessions and `Ctrl+R` in the viewer canonicalise
/// the cache directory and the root, not a path per session. The test keeps
/// every call the environment's canonicaliser received.
#[test]
fn load_and_ctrl_r_canonicalise_only_the_cache_directory_and_the_root() {
    use crate::history::provider::walk::test_support::CountingCanonicaliser;
    let home = ClaudeHome::new();
    let canonicaliser = Arc::new(CountingCanonicaliser::default());
    let environment = home
        .environment_on(Arc::new(TestClock::default()))
        .with_canonicaliser(canonicaliser.clone());
    let cache_directory = environment.cache_base().path().to_path_buf();
    let sessions: Vec<_> = ["a", "b", "c"]
        .iter()
        .enumerate()
        .map(|(index, name)| home.write(name, 5 + index as u32, &["question"]))
        .collect();
    let loaded = home.rows(&environment);
    let canonicalised_by_load = canonicaliser.canonicalised();
    let mut app = app_reading(loaded, environment);
    app.selected = Some(0);
    app.enter_view_mode(80);
    home.append(&sessions[2], 20, "follow-up");

    press_refresh(&mut app);

    let canonicalised_by_refresh =
        canonicaliser.canonicalised()[canonicalised_by_load.len()..].to_vec();
    let projects = home
        .storage()
        .roots_in(&crate::history::provider::RootEnvironment::of_process())
        .unwrap()[0]
        .path
        .clone();
    assert_eq!(
        canonicalised_by_load,
        [cache_directory, projects.clone()],
        "the load of three sessions canonicalises the cache directory and the root once each"
    );
    assert_eq!(
        canonicalised_by_refresh,
        [projects],
        "Ctrl+R canonicalises the root once"
    );
}

/// The file opened directly (`rearview <file>`) by its canonical path
/// canonicalises the root once, for choosing the storage and reading the
/// session, then the cache directory once. It doesn't canonicalise the file
/// or its directory.
#[test]
fn direct_file_by_canonical_path_canonicalises_only_the_root_and_the_cache_directory() {
    use crate::history::environment::test_support::waiting_operation;
    use crate::history::provider::walk::Canonicaliser;
    use crate::history::provider::walk::test_support::CountingCanonicaliser;
    let home = ClaudeHome::new();
    let transcript = home.write("a", 5, &["question"]);
    let canonicaliser = Arc::new(CountingCanonicaliser::default());
    let environment = home.environment().with_canonicaliser(canonicaliser.clone());
    let canonical = canonicaliser.canonicalise(&transcript).unwrap();
    let before = canonicaliser.canonicalised().len();
    let cache_directory = environment.cache_base().path().to_path_buf();
    let operation = waiting_operation(&environment);

    let read =
        crate::history::provider::open_direct_file(&environment, &canonical, false, &operation);

    operation.finish().fail_if_low_space().unwrap();
    assert!(matches!(
        read,
        Ok(crate::history::provider::DirectFileRead::Session { .. })
    ));
    let projects = home
        .storage()
        .roots_in(&crate::history::provider::RootEnvironment::of_process())
        .unwrap()[0]
        .path
        .clone();
    assert_eq!(
        canonicaliser.canonicalised()[before..],
        [projects, cache_directory],
        "the root and the cache directory canonicalise once each"
    );
}

/// The viewer of `home`'s first session, rendering through a gated worker.
fn gated_viewer_on(home: &ClaudeHome) -> (App, Gate) {
    let mut app = viewer_on(home);
    let (worker, gate) = gated_worker();
    app.viewer_render = Some(worker);
    (app, gate)
}

/// `Ctrl+R`, the session refresh it asks for, and the read of the refreshed
/// copy, without waiting for the render the read requests.
pub(super) fn refresh_and_receive_read(app: &mut App) {
    request_refresh(app);
    assert!(
        app.complete_pending_view_refresh(test_waits::VIEWER_READ_LANDS),
        "the reload's read arrives"
    );
}

/// The render stopped at the gate returns stopped, the reload's tail is put
/// after the entries the view keeps, and the reload's render reaches the
/// gate with timing shown.
fn stop_first_render_and_reach_timed_one(app: &mut App, gate: &Gate) {
    gate.let_one_through();
    assert!(
        !gate.next_return().finished,
        "the reload's read stops the running render"
    );
    test_waits::finish_waiting_tail(app);
    assert_eq!(gate.next_render(), (ToolDisplayMode::Hidden, true));
}

/// The render with timing shown, let through the gate, finishes and its
/// rows show.
fn finish_timed_render(app: &mut App, gate: &Gate) {
    gate.let_one_through();
    test_waits::finish_view_render(app, VIEWPORT);
    assert_eq!(
        gate.next_return(),
        Seen {
            tool_display: ToolDisplayMode::Hidden,
            show_timing: true,
            finished: true,
        },
        "the render with timing shown finishes"
    );
}

#[test]
fn refresh_during_display_key_render_shows_new_messages_in_new_mode() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let (mut app, gate) = gated_viewer_on(&home);
    press_now(&mut app, KeyCode::Char('i'));
    assert_eq!(gate.next_render(), (ToolDisplayMode::Hidden, true));

    write_messages(&path, &numbered(0..32));
    refresh_and_receive_read(&mut app);
    stop_first_render_and_reach_timed_one(&mut app, &gate);
    finish_timed_render(&mut app, &gate);

    assert!(view_text(&app).contains("message 31"));
}

#[test]
fn reader_at_bottom_during_display_key_render_stays_at_bottom_of_reload() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let (mut app, gate) = gated_viewer_on(&home);
    app.handle_key(KeyCode::End, KeyModifiers::empty(), VIEWPORT);
    press_now(&mut app, KeyCode::Char('i'));
    gate.next_render();

    write_messages(&path, &numbered(0..32));
    refresh_and_receive_read(&mut app);
    stop_first_render_and_reach_timed_one(&mut app, &gate);
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);

    let state = view(&app);
    assert_eq!(
        state.scroll_offset,
        state.total_lines - VIEWPORT,
        "the view stays at the bottom"
    );
    assert_eq!(arrived_below(&app), Some(2));
}

#[test]
fn reader_who_scrolled_during_render_keeps_message_at_top() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_timed_messages(&path, 30);
    let (mut app, gate) = gated_viewer_on(&home);
    press_now(&mut app, KeyCode::Char('i'));
    gate.next_render();

    scroll_to_message(&mut app, "message 10");
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);

    assert!(
        top_row_text(&app).contains("message 10"),
        "the message scrolled to during the render stays at the top: {}",
        top_row_text(&app)
    );
}

/// The viewer of `home`'s session of 30 messages, rendering through a gated
/// worker, after a refresh's read of 31 messages arrived: that reload's
/// render waits at the gate.
fn viewer_with_reload_render_at_gate(home: &ClaudeHome) -> (App, Gate) {
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..30));
    let (mut app, gate) = gated_viewer_on(home);
    write_messages(&path, &numbered(0..31));
    refresh_and_receive_read(&mut app);
    gate.next_render();
    (app, gate)
}

/// A second `Ctrl+R` and its session refresh, after the transcript grew to
/// 32 messages.
fn finish_second_refresh(home: &ClaudeHome, app: &mut App) {
    write_messages(&home.transcript("session"), &numbered(0..32));
    request_refresh(app);
}

#[test]
fn refresh_finishing_during_reloads_render_reads_once_its_rows_show() {
    let home = ClaudeHome::new();
    let (mut app, gate) = viewer_with_reload_render_at_gate(&home);

    finish_second_refresh(&home, &mut app);
    let read_during_render =
        app.is_reading_open_session() || app.complete_pending_view_refresh(Duration::ZERO);
    gate.let_one_through();
    let first_render = gate.next_return();
    test_waits::finish_view_render(&mut app, VIEWPORT);
    let first_rows = view_text(&app);
    let reads_once_rows_show = app.is_reading_open_session();
    gate.let_one_through();
    let second_arrived = test_waits::finish_pending_view_reload(&mut app, VIEWPORT);

    assert!(
        !read_during_render,
        "the second refresh's read doesn't start during the first reload's render"
    );
    assert!(
        first_render.finished
            && first_rows.contains("message 30")
            && !first_rows.contains("message 31"),
        "the first reload's rows show: {first_rows:?}"
    );
    assert!(
        reads_once_rows_show,
        "the second refresh's read starts once they show"
    );
    assert!(
        second_arrived && view_text(&app).contains("message 31"),
        "the second read's rows show"
    );
}

#[test]
fn display_key_during_reloads_render_stops_it_and_shows_reload_in_new_mode() {
    let home = ClaudeHome::new();
    let (mut app, gate) = viewer_with_reload_render_at_gate(&home);

    press_now(&mut app, KeyCode::Char('i'));
    stop_first_render_and_reach_timed_one(&mut app, &gate);
    finish_timed_render(&mut app, &gate);

    assert!(view_text(&app).contains("message 30"));
}

#[test]
fn leaving_viewer_during_reloads_render_drops_reload_queued_behind_it() {
    let home = ClaudeHome::new();
    let (mut app, gate) = viewer_with_reload_render_at_gate(&home);
    finish_second_refresh(&home, &mut app);

    press_now(&mut app, KeyCode::Char('q'));
    gate.let_one_through();

    assert!(matches!(app.app_mode(), AppMode::List));
    assert!(
        !app.is_reading_open_session()
            && !test_waits::finish_pending_view_reload(&mut app, VIEWPORT),
        "the queued reload is dropped with the viewer"
    );
}

/// The viewer's mode cell, as the event loop's next pass draws it.
fn mode_cell_on_next_pass(app: &mut App) -> String {
    app.note_open_session_update();
    super::viewer_render_tests::mode_cell(&super::viewer_render_tests::bottom_row(app)).to_owned()
}

#[test]
fn updating_seconds_restart_once_reloads_rows_show_while_next_refresh_runs() {
    let home = ClaudeHome::new();
    let (mut app, gate) = viewer_with_reload_render_at_gate(&home);
    app.note_open_session_update();
    finish_second_refresh(&home, &mut app);

    app.clock().sleep(Duration::from_secs(3));
    let during_render = mode_cell_on_next_pass(&mut app);
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);
    let rows_shown = mode_cell_on_next_pass(&mut app);
    app.clock().sleep(Duration::from_secs(1));
    let second_later = mode_cell_on_next_pass(&mut app);
    gate.let_one_through();
    test_waits::finish_pending_view_reload(&mut app, VIEWPORT);

    assert!(
        during_render.ends_with(" updating 3s"),
        "the seconds count from the refresh: {during_render:?}"
    );
    assert!(
        rows_shown.ends_with(" updating"),
        "the spinner stays and the seconds start again: {rows_shown:?}"
    );
    assert!(
        second_later.ends_with(" updating 1s"),
        "the seconds count from the rows shown: {second_later:?}"
    );
}

#[test]
fn click_on_output_during_reloads_render_expands_it_in_new_read() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    let subagent = home.project().join("session/subagents/agent-x.jsonl");
    let mut lines = vec![user_line("intro")];
    lines.extend(tool_run_lines());
    lines.push(user_line("outro"));
    write_lines(&path, lines);
    write_subagent_turns(&subagent, 1, 0);
    let (mut app, gate) = gated_viewer_on(&home);
    assert!(!view_text(&app).contains("src/lib.rs"));

    // The new turns splice in above the run, so its entries move.
    write_subagent_turns(&subagent, 3, 0);
    refresh_and_receive_read(&mut app);
    gate.next_render();
    let frame = Rect::new(0, 0, 80, 30);
    let row = {
        let state = view(&app);
        let layout = crate::tui::ui::view_layout_rects(frame, &app, state);
        let line = state
            .rendered_lines
            .iter()
            .position(|line| line.clickable)
            .expect("the run's row is clickable");
        layout.content.y + (line - state.scroll_offset) as u16
    };
    assert!(app.handle_view_click(row, frame));
    finish_render_without_another(&mut app, &gate, "reload");

    assert!(
        view_text(&app).contains("src/lib.rs"),
        "the run clicked in the earlier read's rows expands in the new read"
    );
}

/// Focus the message showing `text`, as message navigation would.
pub(super) fn focus_message(app: &mut App, text: &str) {
    let message_index = scroll_to_message(app, text);
    if let AppMode::View(state) = &mut app.app_mode {
        state.message_nav_active = true;
        state.focus = Some(Focus::message(message_index));
    }
}

#[test]
fn message_copy_during_reloads_render_copies_new_read_once_rows_arrive() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let (mut app, gate) = gated_viewer_on(&home);
    app.set_clipboard_writer_for_test(record_copy);
    focus_message(&mut app, "message 1");
    write_messages(
        &path,
        &["message 0", "message 1, edited", "message 2"].map(str::to_owned),
    );
    refresh_and_receive_read(&mut app);
    gate.next_render();
    COPIED.with(|copied| copied.borrow_mut().clear());

    press_now(&mut app, KeyCode::Char('y'));
    let copied_during_render = COPIED.with(|copied| copied.borrow().clone());
    let is_updating = app.is_open_session_updating();
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);
    let copied = COPIED.with(|copied| copied.borrow().clone());

    assert!(
        copied_during_render.is_empty(),
        "the copy waits for the reload's rows: {copied_during_render:?}"
    );
    assert!(
        is_updating,
        "the viewer shows the session as updating until the rows arrive"
    );
    assert!(
        copied.len() == 1 && copied[0].contains("message 1, edited"),
        "the copy runs on the new read once its rows arrive: {copied:?}"
    );
}

#[test]
fn message_copy_during_display_key_render_copies_at_once() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let (mut app, gate) = gated_viewer_on(&home);
    app.set_clipboard_writer_for_test(record_copy);
    focus_message(&mut app, "message 1");
    press_now(&mut app, KeyCode::Char('i'));
    gate.next_render();
    COPIED.with(|copied| copied.borrow_mut().clear());

    press_now(&mut app, KeyCode::Char('y'));

    let copied = COPIED.with(|copied| copied.borrow().clone());
    assert!(
        copied.len() == 1 && copied[0].contains("message 1"),
        "the copy runs while the render runs: {copied:?}"
    );
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);
}

#[test]
fn message_copy_during_reloads_render_of_file_outside_every_root_waits_for_its_rows() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_messages(&path, &numbered(0..3));
    let mut app = opened_outside_every_root(&path);
    let (worker, gate) = gated_worker();
    app.viewer_render = Some(worker);
    app.set_clipboard_writer_for_test(record_copy);
    focus_message(&mut app, "message 1");
    write_messages(
        &path,
        &["message 0", "message 1, edited", "message 2"].map(str::to_owned),
    );
    app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, VIEWPORT);
    app.serve_direct_file_read();
    assert!(app.complete_pending_view_refresh(test_waits::VIEWER_READ_LANDS));
    gate.next_render();
    COPIED.with(|copied| copied.borrow_mut().clear());

    press_now(&mut app, KeyCode::Char('y'));
    let copied_during_render = COPIED.with(|copied| copied.borrow().clone());
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);
    let copied = COPIED.with(|copied| copied.borrow().clone());

    assert!(
        copied_during_render.is_empty(),
        "the copy waits for the reload's rows: {copied_during_render:?}"
    );
    assert!(
        copied.len() == 1 && copied[0].contains("message 1, edited"),
        "the copy runs on the new read once its rows arrive: {copied:?}"
    );
}

/// A user message, a run of two calls, then `texts` as user messages.
fn write_run_then_messages(path: &Path, texts: &[String]) {
    let mut lines = vec![user_line("intro")];
    lines.extend(tool_run_lines());
    lines.extend(texts.iter().map(|text| user_line(text)));
    write_lines(path, lines);
}

/// The viewer of a run and `message 0` to `message 19`, the reader at the
/// bottom, after the tools display key (`t`) was pressed during the render
/// of a reload that reads `texts` after the run, and that render in the new
/// mode showed; and the message ranges shown before.
fn press_tools_key_during_reload_of(home: &ClaudeHome, texts: &[String]) -> (App, usize) {
    let path = home.transcript("session");
    write_run_then_messages(&path, &numbered(0..20));
    let (mut app, gate) = gated_viewer_on(home);
    app.handle_key(KeyCode::End, KeyModifiers::empty(), VIEWPORT);
    let ranges_before = view(&app).message_ranges.len();
    write_run_then_messages(&path, texts);
    refresh_and_receive_read(&mut app);
    gate.next_render();

    press_now(&mut app, KeyCode::Char('t'));
    gate.let_one_through();
    assert!(
        !gate.next_return().finished,
        "the display key stops the reload's render"
    );
    gate.next_render();
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);
    (app, ranges_before)
}

#[test]
fn tools_key_during_reload_without_new_messages_doesnt_highlight_count() {
    let home = ClaudeHome::new();
    let mut texts = numbered(0..20);
    texts[19] = "message 19, edited".to_owned();

    let (app, ranges_before) = press_tools_key_during_reload_of(&home, &texts);

    assert_ne!(
        view(&app).message_ranges.len(),
        ranges_before,
        "the tools mode changes how many ranges the messages make"
    );
    assert!(
        view(&app).count_highlight.is_none(),
        "neither the total nor `↓ N new` is highlighted without a new message"
    );
}

/// An assistant message of one call, whose input of six lines, `<word> 1` to
/// `<word> 6`, is truncated in truncated mode: `<word> 6` shows once the
/// input is expanded.
pub(super) fn long_call_line(id: &str, word: &str) -> String {
    let command = (1..=6)
        .map(|line| format!("{word} {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::json!({
        "type": "assistant",
        "timestamp": "2024-01-01T00:00:00Z",
        "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}
        ]}
    })
    .to_string()
}

/// A message, a long call of `first` lines, a long call of `second` lines
/// (see [`long_call_line`]), then `texts` as messages.
fn write_two_long_calls_then(path: &Path, texts: &[String]) {
    let mut lines = vec![
        user_line("intro"),
        long_call_line("toolu_1", "first"),
        long_call_line("toolu_2", "second"),
    ];
    lines.extend(texts.iter().map(|text| user_line(text)));
    write_lines(path, lines);
}

/// [`gated_viewer_on`] in truncated mode (`tools·trn`), that render shown.
fn gated_truncated_viewer_on(home: &ClaudeHome) -> (App, Gate) {
    let (mut app, gate) = gated_viewer_on(home);
    press_now(&mut app, KeyCode::Char('t'));
    assert_eq!(gate.next_render(), (ToolDisplayMode::Truncated, false));
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);
    assert!(gate.next_return().finished);
    (app, gate)
}

/// A click on the shown rows of the call whose input shows `word`, which
/// expands or collapses it.
pub(super) fn click_call(app: &mut App, word: &str) {
    let frame = Rect::new(0, 0, 80, 30);
    let state = view(app);
    let row = state
        .rendered_lines
        .iter()
        .position(|line| line.clickable && line.text().contains(word))
        .unwrap_or_else(|| panic!("a click on the `{word}` call's rows toggles it"));
    let screen_row = crate::tui::ui::view_layout_rects(frame, app, state)
        .content
        .y
        + (row - state.scroll_offset) as u16;
    assert!(app.handle_view_click(screen_row, frame));
}

/// The render at the gate, let through, finishes and its rows show; the
/// expand before it requested no render of its own.
fn finish_render_without_another(app: &mut App, gate: &Gate, when: &str) {
    gate.let_one_through();
    test_waits::finish_view_render(app, VIEWPORT);
    assert!(
        gate.next_return().finished,
        "{when}: the expand doesn't stop the pending render"
    );
    assert!(
        !gate.took_waiting_render(),
        "{when}: the expand doesn't request a render"
    );
}

#[test]
fn expand_during_reloads_render_shows_expanded_once_its_rows_show() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_two_long_calls_then(&path, &[]);
    let (mut app, gate) = gated_truncated_viewer_on(&home);
    write_two_long_calls_then(&path, &numbered(0..1));
    refresh_and_receive_read(&mut app);
    gate.next_render();

    click_call(&mut app, "first");
    finish_render_without_another(&mut app, &gate, "reload");

    let text = view_text(&app);
    assert!(
        text.contains("message 0") && text.contains("first 6"),
        "the reload's rows show with the call expanded: {text:?}"
    );
}

#[test]
fn expand_during_display_keys_render_shows_expanded_once_its_rows_show() {
    for key in ['T', 'i'] {
        let home = ClaudeHome::new();
        write_two_long_calls_then(&home.transcript("session"), &[]);
        let (mut app, gate) = gated_truncated_viewer_on(&home);
        press_now(&mut app, KeyCode::Char(key));
        gate.next_render();

        click_call(&mut app, "first");
        finish_render_without_another(&mut app, &gate, &format!("`{key}`"));

        assert!(
            view_text(&app).contains("first 6"),
            "`{key}`: the call shows expanded"
        );
    }
}

#[test]
fn expand_during_tools_keys_render_into_full_mode_keeps_output_expanded_for_truncated_mode() {
    let home = ClaudeHome::new();
    write_two_long_calls_then(&home.transcript("session"), &[]);
    let (mut app, gate) = gated_truncated_viewer_on(&home);
    press_now(&mut app, KeyCode::Char('t'));
    assert_eq!(gate.next_render(), (ToolDisplayMode::Full, false));

    click_call(&mut app, "first");
    assert!(
        view(&app).entries_to_render_again.is_empty(),
        "the call's entry doesn't render again: a call doesn't toggle in `tools·all`"
    );
    finish_render_without_another(&mut app, &gate, "`t`");
    for mode in [ToolDisplayMode::Hidden, ToolDisplayMode::Truncated] {
        press_now(&mut app, KeyCode::Char('t'));
        assert_eq!(gate.next_render(), (mode, false));
        gate.let_one_through();
        test_waits::finish_view_render(&mut app, VIEWPORT);
        assert!(gate.next_return().finished);
    }

    assert!(
        view_text(&app).contains("first 6"),
        "the call shows expanded back in truncated mode"
    );
}

#[test]
fn refresh_read_after_expand_keeps_expansion_shown_through_reloads_render() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_two_long_calls_then(&path, &[]);
    let (mut app, gate) = gated_truncated_viewer_on(&home);
    click_call(&mut app, "first");
    test_waits::finish_view_render(&mut app, VIEWPORT);
    assert!(
        view_text(&app).contains("first 6"),
        "the call shows expanded"
    );

    write_two_long_calls_then(&path, &numbered(0..1));
    refresh_and_receive_read(&mut app);
    gate.next_render();
    let during_render = view_text(&app);
    gate.let_one_through();
    test_waits::finish_view_render(&mut app, VIEWPORT);

    assert!(
        during_render.contains("first 6"),
        "the call stays expanded while the reload renders"
    );
    let text = view_text(&app);
    assert!(
        text.contains("message 0") && text.contains("first 6"),
        "the reload's rows show with the call expanded: {text:?}"
    );
}

#[test]
fn two_expands_during_single_pending_render_both_show() {
    let home = ClaudeHome::new();
    write_two_long_calls_then(&home.transcript("session"), &[]);
    let (mut app, gate) = gated_truncated_viewer_on(&home);
    press_now(&mut app, KeyCode::Char('i'));
    gate.next_render();

    click_call(&mut app, "first");
    click_call(&mut app, "second");
    finish_render_without_another(&mut app, &gate, "`i`");

    let text = view_text(&app);
    assert!(
        text.contains("first 6") && text.contains("second 6"),
        "both calls show expanded: {text:?}"
    );
    assert_shown_rows_are_whole_render(&app);
}

/// The shown rows, messages, calls of expanded runs and kept calls equal a
/// whole render of the shown conversation with the view's options.
pub(super) fn assert_shown_rows_are_whole_render(app: &App) {
    use crate::tui::viewer::{CallRange, MessageRange, RenderedLine, render_parsed_conversation};
    let state = view(app);
    let whole =
        render_parsed_conversation(&state.parsed_conversation, &app.view_render_options(state));
    let rows = |lines: &[RenderedLine]| {
        lines
            .iter()
            .map(|line| {
                (
                    line.spans.clone(),
                    line.tool_output_id.clone(),
                    line.clickable,
                )
            })
            .collect::<Vec<_>>()
    };
    let messages = |messages: &[MessageRange]| {
        messages
            .iter()
            .map(|message| (message.entry_index, message.start_line, message.end_line))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        rows(&state.rendered_lines),
        rows(&whole.lines),
        "the rows are a whole render's"
    );
    assert_eq!(
        messages(&state.message_ranges),
        messages(&whole.messages),
        "the messages are a whole render's"
    );
    let calls = |calls: &[CallRange]| {
        calls
            .iter()
            .map(|call| {
                (
                    call.input.id.clone(),
                    call.result.as_ref().map(|result| result.id.clone()),
                    call.rows(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        calls(&state.call_ranges),
        calls(&whole.calls),
        "the calls of the expanded runs are a whole render's"
    );
    assert_eq!(
        state.detail_calls, whole.detail_calls,
        "the kept calls are a whole render's"
    );
}

/// The text and calls of the run of [`write_two_long_calls_then`]'s calls
/// expanded, in summary mode.
fn assert_run_shows_expanded(app: &App, when: &str) {
    let text = view_text(app);
    assert!(
        text.contains("(expanded):") && text.contains("first 1") && text.contains("second 1"),
        "{when}: the run shows expanded: {text:?}"
    );
    assert_eq!(
        view(app).call_ranges.len(),
        2,
        "{when}: `]` steps through the run's calls"
    );
}

#[test]
fn run_expand_during_reloads_render_shows_expanded_once_its_rows_show() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_two_long_calls_then(&path, &[]);
    let (mut app, gate) = gated_viewer_on(&home);
    write_two_long_calls_then(&path, &numbered(0..1));
    refresh_and_receive_read(&mut app);
    gate.next_render();

    click_call(&mut app, "Ran 2 shell commands");
    finish_render_without_another(&mut app, &gate, "reload");

    assert!(
        view_text(&app).contains("message 0"),
        "the reload's rows show"
    );
    assert_run_shows_expanded(&app, "reload");
}

#[test]
fn run_expand_during_display_keys_render_shows_expanded_once_its_rows_show() {
    for key in ['T', 'i'] {
        let home = ClaudeHome::new();
        write_two_long_calls_then(&home.transcript("session"), &[]);
        let (mut app, gate) = gated_viewer_on(&home);
        press_now(&mut app, KeyCode::Char(key));
        gate.next_render();

        click_call(&mut app, "Ran 2 shell commands");
        finish_render_without_another(&mut app, &gate, &format!("`{key}`"));

        assert_run_shows_expanded(&app, &format!("`{key}`"));
    }
}

/// The viewer of [`write_two_long_calls_then`]'s run, rendering through a
/// gated worker, the run's message focused, after a refresh's read that
/// adds `message 0`: that reload's render waits at the gate.
fn run_focused_during_reloads_render(home: &ClaudeHome) -> (App, Gate) {
    let path = home.transcript("session");
    write_two_long_calls_then(&path, &[]);
    let (mut app, gate) = gated_viewer_on(home);
    focus_message(&mut app, "Ran 2 shell commands");
    write_two_long_calls_then(&path, &numbered(0..1));
    refresh_and_receive_read(&mut app);
    gate.next_render();
    (app, gate)
}

/// The first call of the run of [`write_two_long_calls_then`]'s calls is
/// focused.
fn assert_first_call_focused(app: &App) {
    let focused = focused_call_id(app).expect("a call is focused");
    assert!(
        focused.0.ends_with(":id:toolu_1"),
        "the run's first call is focused: {focused:?}"
    );
}

#[test]
fn run_expand_at_its_stop_during_reloads_render_focuses_first_call_after_both_renders() {
    let home = ClaudeHome::new();
    let (mut app, gate) = run_focused_during_reloads_render(&home);

    press_now(&mut app, KeyCode::Right);
    let focused_during_render = focused_call_id(&app);
    finish_render_without_another(&mut app, &gate, "reload");

    assert!(
        focused_during_render.is_none(),
        "no call is focused before the run's calls show: {focused_during_render:?}"
    );
    assert!(
        view_text(&app).contains("message 0"),
        "the reload's rows show"
    );
    assert_run_shows_expanded(&app, "reload");
    assert_first_call_focused(&app);
}

#[test]
fn message_copy_after_run_expand_at_its_stop_during_reloads_render_copies_first_call() {
    let home = ClaudeHome::new();
    let (mut app, gate) = run_focused_during_reloads_render(&home);
    app.set_clipboard_writer_for_test(record_copy);
    COPIED.with(|copied| copied.borrow_mut().clear());

    press_now(&mut app, KeyCode::Right);
    press_now(&mut app, KeyCode::Char('y'));
    let copied_during_render = COPIED.with(|copied| copied.borrow().clone());
    finish_render_without_another(&mut app, &gate, "reload");
    let copied = COPIED.with(|copied| copied.borrow().clone());

    assert!(
        copied_during_render.is_empty(),
        "the copy waits for the reload's rows: {copied_during_render:?}"
    );
    assert_first_call_focused(&app);
    assert!(
        copied.len() == 1 && copied[0].contains("first 1") && !copied[0].contains("second 1"),
        "the copy runs once the run's first call is focused, and copies that call: {copied:?}"
    );
}

#[test]
fn expand_of_call_gone_from_reloads_read_is_dropped_without_render() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    write_two_long_calls_then(&path, &[]);
    let (mut app, gate) = gated_truncated_viewer_on(&home);
    // The transcript is rewritten without the calls' lines.
    write_messages(&path, &["intro".to_owned()]);
    refresh_and_receive_read(&mut app);
    gate.next_render();

    click_call(&mut app, "first");
    let state = view(&app);
    assert!(
        state.entries_to_render_again.is_empty() && state.expanded_tool_outputs.is_empty(),
        "the call missing from the reload's read isn't expanded"
    );
    finish_render_without_another(&mut app, &gate, "reload");

    let text = view_text(&app);
    assert!(
        text.contains("intro") && !text.contains("first"),
        "the reload's rows show without the call: {text:?}"
    );
}

#[test]
fn tools_key_during_reload_counts_new_messages_for_badge() {
    let home = ClaudeHome::new();

    let (app, _) = press_tools_key_during_reload_of(&home, &numbered(0..22));

    assert_eq!(arrived_below(&app), Some(2), "`↓ 2 new` shows");
}
