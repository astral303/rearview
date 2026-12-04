//! Enter on a result of the session list's search opens the viewer with the
//! list's query as its search, at its first stop, and `n` and `N` step
//! between the stops: keys in, rendered rows out.

use super::claude_home::{ClaudeHome, app_reading, viewer_text};
use super::search_texts_tests::{cached_rows, caching_environment, receive_until};
use super::test_waits::{finish_pending_open, finish_view_render, finish_view_search};
use super::viewer_search_tests::status_bar;
use super::*;
use crate::agent::refs::MessageRange;
use crate::cache_file::test_support::TemporaryCacheDirectory;
use crate::search::lexical::stops::StopRule;
use crate::time_filter::TimeFilter;
use crate::tui::viewer::StopBlockKind;
use chrono::TimeZone;
use serde_json::{Value, json};

const VIEWPORT: usize = 20;
const FRAME_WIDTH: usize = 120;

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(code, KeyModifiers::NONE, VIEWPORT);
}

fn type_into(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c));
    }
}

fn view(app: &App) -> &ViewState {
    match app.app_mode() {
        AppMode::View(state) => state,
        AppMode::List => panic!("the viewer is closed"),
    }
}

/// A record sent `second` seconds past noon.
fn record(kind: &str, second: u32, content: Value) -> Value {
    json!({
        "type": kind,
        "timestamp": format!("2026-10-01T12:00:{second:02}Z"),
        "message": {"role": kind, "content": content},
    })
}

fn prompt(second: u32, text: &str) -> Value {
    record("user", second, json!(text))
}

fn reply(second: u32, blocks: Value) -> Value {
    record("assistant", second, blocks)
}

fn call(second: u32, id: &str, tool: &str, input: Value) -> Value {
    reply(
        second,
        json!([{"type": "tool_use", "id": id, "name": tool, "input": input}]),
    )
}

fn result(second: u32, id: &str, text: &str) -> Value {
    record(
        "user",
        second,
        json!([{"type": "tool_result", "tool_use_id": id, "content": text}]),
    )
}

/// The session of the mockup: a prompt, a run of a read, an edit and a shell
/// command, and a reply. The edit and the reply contain `assertNotIn`, `Fix`
/// and `Version`; the read's long result contains `Fix Version` below its
/// truncation.
fn release_notes_session() -> Vec<Value> {
    let read: String = (1..=64)
        .map(|line| match line {
            41 => "    41→    def test_notes_skip_unversioned(self):\n".to_owned(),
            43 => "    43→        self.assertIn(\"Fix Version\", notes)\n".to_owned(),
            line => format!("    {line}→        pass\n"),
        })
        .collect();
    vec![
        prompt(
            0,
            "Change the test: a ticket without one is left out of the notes.",
        ),
        call(
            1,
            "toolu_read",
            "Read",
            json!({"file_path": "tests/test_release_notes.py"}),
        ),
        result(2, "toolu_read", &read),
        call(
            3,
            "toolu_edit",
            "Edit",
            json!({
                "file_path": "tests/test_release_notes.py",
                "old_string": "        self.assertIn(\"Fix Version\", notes)",
                "new_string": "        self.assertNotIn(\"Fix Version\", notes)",
            }),
        ),
        result(
            4,
            "toolu_edit",
            "The file tests/test_release_notes.py has been updated successfully.",
        ),
        call(
            5,
            "toolu_bash",
            "Bash",
            json!({"command": "python -m pytest tests/test_release_notes.py -q"}),
        ),
        result(
            6,
            "toolu_bash",
            "..............  [100%]\n14 passed in 0.41s",
        ),
        reply(
            7,
            json!([{"type": "text", "text": "The test now uses assertNotIn for \"Fix Version\": a triage ticket no longer appears in the notes. 14 tests pass."}]),
        ),
    ]
}

/// `home`'s sessions listed over a session cache, `query` typed in the
/// list's search, and Enter on the first result, with the viewer shown.
/// The cache comes first so the app drops before it.
fn opened_from_search(home: &ClaudeHome, query: &str) -> (TemporaryCacheDirectory, App) {
    let (cache, mut app) = showing_first_rows_from_search(home, query);
    finish_view_render(&mut app, VIEWPORT);
    (cache, app)
}

/// [`opened_from_search`] once the viewer shows its first rows, before any
/// render after them.
fn showing_first_rows_from_search(
    home: &ClaudeHome,
    query: &str,
) -> (TemporaryCacheDirectory, App) {
    let (cache, environment) = caching_environment(home);
    let rows = cached_rows(home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    type_into(&mut app, query);
    receive_until(&mut app, |app| !app.has_search_work_in_flight());
    assert!(
        !app.filtered.is_empty(),
        "the list finds a session for {query:?}"
    );
    press(&mut app, KeyCode::Enter);
    assert!(finish_pending_open(&mut app, FRAME_WIDTH));
    (cache, app)
}

/// The text of the rows of the current stop's line.
fn current_stop_text(app: &App) -> String {
    let state = view(app);
    let rows = state
        .current_stop_rows
        .clone()
        .expect("the current stop's rows are found");
    state.rendered_lines[rows]
        .iter()
        .map(crate::tui::viewer::RenderedLine::text)
        .collect()
}

/// True when the current stop's rows show on screen.
fn current_stop_is_on_screen(app: &App) -> bool {
    let state = view(app);
    let rows = state.current_stop_rows.clone().unwrap_or_default();
    let screen = state.scroll_offset..state.scroll_offset + VIEWPORT;
    !rows.is_empty() && screen.contains(&rows.start) && rows.end <= screen.end
}

#[test]
fn enter_on_result_opens_at_stop_inside_collapsed_run_with_run_expanded() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());

    let (_cache, app) = opened_from_search(&home, "assertNotIn Fix Version");

    let state = view(&app);
    assert!(
        state.tool_display.is_summary() && !state.show_thinking,
        "the tools mode and the thinking mode stay"
    );
    assert_eq!(
        state.search_stops.position,
        StopPosition::On(0),
        "the edit is the first stop"
    );
    assert_eq!(
        state.search_stops.current_stop().map(|stop| stop.kind),
        Some(StopBlockKind::Call)
    );
    let text = viewer_text(&app);
    assert!(
        text.contains("Edit: tests/test_release_notes.py") && text.contains("Bash: python"),
        "the run shows expanded: {text}"
    );
    assert!(
        current_stop_text(&app).contains("self.assertNotIn(\"Fix Version\", notes)"),
        "the current stop is the edit's new line: {:?}",
        current_stop_text(&app)
    );
    assert!(current_stop_is_on_screen(&app), "the current stop shows");
    assert!(
        status_bar(&app).contains(&format!(
            "/ words: assertNotIn Fix Version  1/{}  next  Nprev  ",
            state.search_stops.stops.len()
        )),
        "the bar shows the query and the position: {:?}",
        status_bar(&app)
    );
}

#[test]
fn first_rows_shown_show_first_stops_run_expanded() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());

    let (_cache, app) = showing_first_rows_from_search(&home, "assertNotIn Fix Version");

    let text = viewer_text(&app);
    assert!(
        text.contains("Edit: tests/test_release_notes.py") && text.contains("Bash: python"),
        "the first rows show the run expanded: {text}"
    );
    assert!(
        !app.is_view_render_pending(),
        "no render follows the first to expand the run"
    );
    assert!(
        current_stop_text(&app).contains("self.assertNotIn(\"Fix Version\", notes)"),
        "the view is on the stop from the first rows: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn next_stop_in_thinking_with_thinking_off_shows_that_block_only() {
    let home = ClaudeHome::new();
    home.write_records(
        "thinking",
        &[
            prompt(0, "Check the granite seam before we cut."),
            reply(1, json!([{"type": "text", "text": "Looking."}])),
            reply(
                2,
                json!([
                    {"type": "thinking", "thinking": "The granite seam runs north.", "signature": "a"},
                    {"type": "text", "text": "It runs north."},
                ]),
            ),
            reply(
                3,
                json!([
                    {"type": "thinking", "thinking": "Another thought entirely.", "signature": "b"},
                    {"type": "text", "text": "Done."},
                ]),
            ),
        ],
    );
    let (_cache, mut app) = opened_from_search(&home, "granite seam");
    assert_eq!(
        view(&app).search_stops.current_stop().map(|stop| stop.kind),
        Some(StopBlockKind::Text),
        "the session opens at the prompt"
    );
    assert!(
        !viewer_text(&app).contains("The granite seam runs north."),
        "thinking is hidden before the step"
    );

    press(&mut app, KeyCode::Char('n'));
    finish_view_render(&mut app, VIEWPORT);

    let state = view(&app);
    let text = viewer_text(&app);
    assert!(
        text.contains("The granite seam runs north.") && !text.contains("Another thought"),
        "the stop's thinking block shows, and no other: {text}"
    );
    assert!(
        !state.show_thinking && state.tool_display.is_summary(),
        "the thinking mode and the tools mode stay"
    );
    assert!(current_stop_is_on_screen(&app), "the current stop shows");
}

#[test]
fn stop_in_truncated_result_shows_result_whole() {
    let home = ClaudeHome::new();
    let output: String = (1..=100)
        .map(|line| match line {
            60 => "needle in the haystack\n".to_owned(),
            line => format!("line {line}\n"),
        })
        .collect();
    home.write_records(
        "truncated",
        &[
            prompt(0, "Search the logs."),
            call(1, "toolu_cat", "Bash", json!({"command": "cat build.log"})),
            result(2, "toolu_cat", &output),
            reply(3, json!([{"type": "text", "text": "Found it."}])),
        ],
    );

    let (_cache, app) = opened_from_search(&home, "needle haystack");

    assert!(
        viewer_text(&app).contains("needle in the haystack"),
        "the result shows whole: {}",
        viewer_text(&app)
    );
    assert!(current_stop_text(&app).contains("needle in the haystack"));
    assert!(current_stop_is_on_screen(&app), "the current stop shows");
}

#[test]
fn stop_on_shown_line_of_truncated_result_keeps_result_truncated() {
    let home = ClaudeHome::new();
    let output: String = (1..=100)
        .map(|line| match line {
            2 => "needle in the haystack\n".to_owned(),
            line => format!("line {line}\n"),
        })
        .collect();
    home.write_records(
        "truncated",
        &[
            prompt(0, "Search the logs."),
            call(1, "toolu_cat", "Bash", json!({"command": "cat build.log"})),
            result(2, "toolu_cat", &output),
            reply(3, json!([{"type": "text", "text": "Found it."}])),
        ],
    );

    let (_cache, app) = opened_from_search(&home, "needle haystack");

    let text = viewer_text(&app);
    assert!(
        text.contains("more lines...") && !text.contains("line 100"),
        "the result stays truncated: {text}"
    );
    assert!(current_stop_text(&app).contains("needle in the haystack"));
    assert!(current_stop_is_on_screen(&app), "the current stop shows");
}

#[test]
fn next_stop_in_recap_with_thinking_off_shows_recap_line() {
    let home = ClaudeHome::new();
    home.write_records(
        "recap",
        &[
            prompt(0, "Survey the granite quarry."),
            reply(1, json!([{"type": "text", "text": "Surveying."}])),
            json!({
                "type": "system",
                "subtype": "away_summary",
                "timestamp": "2026-10-01T12:00:02Z",
                "content": "Goal: finish the survey.\nThe granite quarry has two seams.",
            }),
            prompt(3, "Carry on."),
        ],
    );
    let (_cache, mut app) = opened_from_search(&home, "granite quarry");
    assert!(
        !viewer_text(&app).contains("two seams"),
        "the recap is hidden before the step"
    );

    press(&mut app, KeyCode::Char('n'));
    finish_view_render(&mut app, VIEWPORT);

    assert_eq!(
        view(&app).search_stops.current_stop().map(|stop| stop.kind),
        Some(StopBlockKind::Text)
    );
    assert!(
        current_stop_text(&app).contains("The granite quarry has two seams."),
        "the current stop is the recap's line: {:?}",
        current_stop_text(&app)
    );
    assert!(current_stop_is_on_screen(&app), "the current stop shows");
    assert!(!view(&app).show_thinking, "the thinking mode stays off");
}

#[test]
fn next_stop_in_subagents_tool_result_shows_its_call_and_result() {
    let home = ClaudeHome::new();
    let parent = home.write("parent", 10, &["delegate the granite quarry survey"]);
    home.write_subagent_records(
        &parent,
        "a1",
        &[
            prompt(0, "Survey it."),
            call(1, "toolu_cat", "Bash", json!({"command": "cat survey.txt"})),
            result(
                2,
                "toolu_cat",
                "first line\nthe granite quarry survey is complete",
            ),
            reply(3, json!([{"type": "text", "text": "Done."}])),
        ],
    );
    let (_cache, mut app) = opened_from_search(&home, "granite quarry");
    assert_eq!(
        view(&app).search_stops.current_stop().map(|stop| stop.kind),
        Some(StopBlockKind::Text),
        "the session opens at the prompt"
    );

    press(&mut app, KeyCode::Char('n'));
    finish_view_render(&mut app, VIEWPORT);

    let state = view(&app);
    assert_eq!(
        state.search_stops.current_stop().map(|stop| stop.kind),
        Some(StopBlockKind::Result)
    );
    assert!(
        viewer_text(&app).contains("cat survey.txt"),
        "the sub-agent's call shows: {}",
        viewer_text(&app)
    );
    assert!(
        current_stop_text(&app).contains("the granite quarry survey is complete"),
        "the current stop is the result's line: {:?}",
        current_stop_text(&app)
    );
    assert!(current_stop_is_on_screen(&app), "the current stop shows");
    assert!(!state.show_thinking, "the thinking mode stays off");
}

#[test]
fn stop_in_second_thinking_block_with_thinking_off_finds_its_line() {
    let home = ClaudeHome::new();
    home.write_records(
        "thinking",
        &[
            prompt(0, "Check the granite seam."),
            reply(
                1,
                json!([
                    {"type": "thinking", "thinking": "The granite seam runs north.", "signature": "a"},
                    {"type": "thinking", "thinking": "Second thoughts.\n\nThe granite seam runs south.", "signature": "b"},
                    {"type": "text", "text": "Done."},
                ]),
            ),
        ],
    );
    let (_cache, mut app) = opened_from_search(&home, "granite seam");

    press(&mut app, KeyCode::Char('N'));
    finish_view_render(&mut app, VIEWPORT);

    let text = viewer_text(&app);
    assert!(
        text.contains("runs south") && !text.contains("runs north"),
        "the second thinking block shows alone: {text}"
    );
    assert!(
        current_stop_text(&app).contains("The granite seam runs south."),
        "the current stop is the second block's line: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn stop_in_subagent_message_shows_that_message_with_thinking_off() {
    let home = ClaudeHome::new();
    let parent = home.write("parent", 10, &["delegate the survey"]);
    home.write_subagent(&parent, "a1", 10, &["survey the granite quarry"]);

    let (_cache, app) = opened_from_search(&home, "granite quarry");

    let state = view(&app);
    assert!(!state.show_thinking, "the thinking mode stays off");
    assert!(
        viewer_text(&app).contains("survey the granite quarry"),
        "the sub-agent's message shows: {}",
        viewer_text(&app)
    );
    assert!(current_stop_text(&app).contains("granite quarry"));
}

#[test]
fn query_without_line_of_every_term_stops_on_lines_with_most_terms() {
    let home = ClaudeHome::new();
    home.write(
        "split",
        10,
        &["rename the cache folder", "then flush the index", "done"],
    );

    let (_cache, app) = opened_from_search(&home, "cache index");

    let state = view(&app);
    assert_eq!(state.search_stops.rule, Some(StopRule::MostTerms(1)));
    assert_eq!(state.search_stops.stops.len(), 2);
    assert!(
        status_bar(&app).contains("/ words: cache index  1/2"),
        "{:?}",
        status_bar(&app)
    );
}

#[test]
fn quoted_phrase_stops_on_exact_text_with_its_case() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());

    let (_cache, app) = opened_from_search(&home, "\"Fix Version\"");

    let state = view(&app);
    assert!(
        !state.search_stops.stops.is_empty() && current_stop_text(&app).contains("Fix Version"),
        "the current stop contains the phrase: {:?}",
        current_stop_text(&app)
    );
    assert!(
        status_bar(&app).contains("/ exact: \"Fix Version\""),
        "the bar labels the query exact: {:?}",
        status_bar(&app)
    );
    assert!(status_bar(&app).contains("Shift+Tab words"));
}

#[test]
fn word_with_underscore_stops_on_exact_text() {
    let home = ClaudeHome::new();
    home.write(
        "underscore",
        10,
        &["run test_release_notes", "test the release notes"],
    );

    let (_cache, app) = opened_from_search(&home, "test_release");

    let state = view(&app);
    assert_eq!(
        state.search_stops.stops.len(),
        1,
        "{:?}",
        state.search_stops
    );
    assert!(current_stop_text(&app).contains("run test_release_notes"));
}

#[test]
fn empty_query_opens_at_top_without_search() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());

    let (_cache, app) = opened_from_search(&home, "");

    let state = view(&app);
    assert!(
        state.search_mode == ViewSearchMode::Off && state.scroll_offset == 0,
        "the session opens at its top without a search"
    );
    assert!(!status_bar(&app).contains("words:"));
}

#[test]
fn header_only_match_opens_at_top_with_zero_of_zero() {
    let home = ClaudeHome::new();
    home.write_records(
        "header",
        &[
            json!({"type": "summary", "summary": "Quarry survey notes", "leafUuid": "leaf"}),
            prompt(0, "start the work"),
            reply(1, json!([{"type": "text", "text": "Started."}])),
        ],
    );

    let (_cache, app) = opened_from_search(&home, "quarry");

    let state = view(&app);
    assert!(
        state.search_mode == ViewSearchMode::Active
            && state.scroll_offset == 0
            && state.search_stops.stops.is_empty(),
        "the session opens at its top with the search open"
    );
    assert!(
        status_bar(&app).contains("/ words: quarry  0/0"),
        "{:?}",
        status_bar(&app)
    );
}

/// `home`'s one session listed over a session cache in semantic mode,
/// `query` typed, the semantic search answering with the session and
/// `metadata`, and Enter on it, with the viewer shown.
fn opened_from_semantic_result(
    home: &ClaudeHome,
    query: &str,
    metadata: SemanticResultMetadata,
) -> (TemporaryCacheDirectory, App) {
    opened_from_semantic_result_in_window(home, query, metadata, TimeFilter::default())
}

/// [`opened_from_semantic_result`] with the list's window `window`.
fn opened_from_semantic_result_in_window(
    home: &ClaudeHome,
    query: &str,
    metadata: SemanticResultMetadata,
    window: TimeFilter,
) -> (TemporaryCacheDirectory, App) {
    use super::semantic_test_helpers::{
        connect_semantic_search_channels, send_semantic_complete_response,
    };
    let (cache, environment) = caching_environment(home);
    let rows = cached_rows(home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.set_list_window(window);
    app.list_search_mode = ListSearchMode::Semantic;
    let (_request_tx, _request_rx, response_tx) = connect_semantic_search_channels(&mut app);
    type_into(&mut app, query);
    app.dispatch_search();
    send_semantic_complete_response(
        &response_tx,
        app.search_generation(),
        vec![0],
        std::collections::HashMap::from([(0, metadata)]),
        SemanticProgress::Complete,
    );
    receive_until(&mut app, |app| !app.has_search_work_in_flight());

    press(&mut app, KeyCode::Enter);
    assert!(finish_pending_open(&mut app, FRAME_WIDTH));
    finish_view_render(&mut app, VIEWPORT);
    (cache, app)
}

/// The metadata of a semantic result whose passage is the messages in
/// `passage`.
fn passage_result(passage: MessageRange) -> SemanticResultMetadata {
    super::semantic_test_helpers::test_semantic_metadata_of_passage(0, "passage", passage)
}

/// Messages `first..=last`.
fn messages(first: usize, last: usize) -> MessageRange {
    MessageRange {
        start: first,
        end: last,
    }
}

/// Four prompts; the first and the third contain every word of
/// `granite quarry`.
const TWO_GRANITE_QUARRIES: [&str; 4] = [
    "map the granite quarry",
    "plan the trip",
    "survey the granite quarry",
    "pack the bags",
];

#[test]
fn semantic_result_opens_at_first_stop_inside_its_passage() {
    let home = ClaudeHome::new();
    home.write("semantic", 10, &TWO_GRANITE_QUARRIES);

    let (_cache, app) =
        opened_from_semantic_result(&home, "granite quarry", passage_result(messages(3, 3)));

    let state = view(&app);
    assert_eq!(state.search_query, "granite quarry");
    assert_eq!(
        (state.search_stops.first_index, state.search_stops.position),
        (0, StopPosition::On(1)),
        "the session's first stop is m1's, outside the passage; the open is on m3's"
    );
    assert!(
        current_stop_text(&app).contains("survey the granite quarry"),
        "the session opens at the passage's line with every word: {:?}",
        current_stop_text(&app)
    );
    assert!(
        status_bar(&app).contains("/ words: granite quarry  2/2"),
        "the bar shows the passage's stop's position: {:?}",
        status_bar(&app)
    );
}

/// Forty prompts: `granite quarry` in m1 and m30, and the passage's text in
/// m20 and m21, below the first screen.
fn long_session_with_passage_between_stops() -> Vec<String> {
    (1..=40)
        .map(|message| match message {
            1 => "survey the granite quarry".to_owned(),
            20 => "the passage begins here".to_owned(),
            21 => "the passage ends here".to_owned(),
            30 => "map the granite quarry".to_owned(),
            message => format!("filler note {message}"),
        })
        .collect()
}

/// The text of the focused message's rows.
fn focused_message_text(app: &App) -> String {
    let state = view(app);
    let message = &state.message_ranges[state.focused_message().expect("a message is focused")];
    state.rendered_lines[message.rows()]
        .iter()
        .map(crate::tui::viewer::RenderedLine::text)
        .collect()
}

/// [`long_session_with_passage_between_stops`] opened at its semantic
/// result for `granite quarry`, the passage m20..m21.
fn opened_at_passage_between_stops(home: &ClaudeHome) -> (TemporaryCacheDirectory, App) {
    let texts = long_session_with_passage_between_stops();
    home.write(
        "long",
        10,
        &texts.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    opened_from_semantic_result(home, "granite quarry", passage_result(messages(20, 21)))
}

#[test]
fn semantic_result_without_stop_in_passage_opens_at_its_first_row() {
    let home = ClaudeHome::new();

    let (_cache, app) = opened_at_passage_between_stops(&home);

    let state = view(&app);
    let focused = &state.message_ranges[state.focused_message().expect("a message is focused")];
    assert!(
        focused_message_text(&app).contains("the passage begins here")
            && focused.start_line == state.scroll_offset
            && state.scroll_offset > 0,
        "the passage's first message is focused, its first row at the top: {:?} at row {}",
        focused_message_text(&app),
        state.scroll_offset
    );
    assert_eq!(state.search_stops.position, StopPosition::Before(1));
    assert!(
        status_bar(&app).contains("/ words: granite quarry  0/2  "),
        "the bar shows the search before a stop: {:?}",
        status_bar(&app)
    );
}

#[test]
fn next_match_from_passage_without_stop_goes_to_first_stop_after_it() {
    let home = ClaudeHome::new();
    let (_cache, mut app) = opened_at_passage_between_stops(&home);

    press(&mut app, KeyCode::Char('n'));
    finish_view_render(&mut app, VIEWPORT);

    assert!(
        current_stop_text(&app).contains("map the granite quarry")
            && current_stop_is_on_screen(&app),
        "`n` goes to m30's stop, the first after the passage: {:?}",
        current_stop_text(&app)
    );
    assert!(
        status_bar(&app).contains("/ words: granite quarry  2/2"),
        "the bar shows the stop's position: {:?}",
        status_bar(&app)
    );
}

#[test]
fn previous_match_from_passage_without_stop_goes_to_last_stop_before_it() {
    let home = ClaudeHome::new();
    let (_cache, mut app) = opened_at_passage_between_stops(&home);

    press(&mut app, KeyCode::Char('N'));
    finish_view_render(&mut app, VIEWPORT);

    assert!(
        current_stop_text(&app).contains("survey the granite quarry")
            && current_stop_is_on_screen(&app),
        "`N` goes to m1's stop, the last before the passage: {:?}",
        current_stop_text(&app)
    );
    assert!(
        status_bar(&app).contains("/ words: granite quarry  1/2"),
        "the bar shows the stop's position: {:?}",
        status_bar(&app)
    );
}

#[test]
fn semantic_result_without_any_match_opens_at_passage() {
    let home = ClaudeHome::new();
    home.write("unmatched", 10, &["plan the trip", "pack the bags"]);

    let (_cache, app) =
        opened_from_semantic_result(&home, "granite quarry", passage_result(messages(2, 2)));

    assert_eq!(view(&app).search_stops.position, StopPosition::Before(0));
    assert!(
        focused_message_text(&app).contains("pack the bags"),
        "the passage's message is focused: {:?}",
        focused_message_text(&app)
    );
    assert!(
        status_bar(&app).contains("/ words: granite quarry  0/0  "),
        "the bar shows `0/0` without any stop: {:?}",
        status_bar(&app)
    );
}

#[test]
fn semantic_passage_with_stops_of_two_origins_opens_at_first_by_precedence() {
    let home = ClaudeHome::new();
    home.write_records(
        "origins",
        &[
            prompt(0, "Start the survey."),
            reply(
                1,
                json!([{"type": "text", "text": "The granite quarry needs a new plan."}]),
            ),
            call(
                2,
                "toolu_edit",
                "Edit",
                json!({
                    "file_path": "plan.md",
                    "old_string": "draft",
                    "new_string": "granite quarry survey",
                }),
            ),
            result(3, "toolu_edit", "The file plan.md has been updated."),
            prompt(4, "Carry on."),
        ],
    );

    let (_cache, app) =
        opened_from_semantic_result(&home, "granite quarry", passage_result(messages(2, 3)));

    assert_eq!(
        view(&app).search_stops.current_stop().map(|stop| stop.kind),
        Some(StopBlockKind::Call),
        "the edit precedes the reply, which comes first in reading order"
    );
    assert!(
        current_stop_text(&app).contains("granite quarry survey"),
        "the current stop is the edit's line: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn semantic_passage_starting_inside_collapsed_run_opens_at_its_call() {
    let home = ClaudeHome::new();
    let mut records: Vec<Value> = (0..30)
        .map(|second| match second {
            0 => prompt(0, "Survey the granite quarry."),
            second => prompt(second, &format!("filler note {second}")),
        })
        .collect();
    records.extend([
        call(
            30,
            "toolu_cat",
            "Bash",
            json!({"command": "cat survey.txt"}),
        ),
        result(31, "toolu_cat", "two seams"),
        reply(
            32,
            json!([{"type": "text", "text": "The survey is filed."}]),
        ),
    ]);
    records.extend((33..43).map(|second| prompt(second, &format!("filler note {second}"))));
    home.write_records("run", &records);

    let (_cache, app) =
        opened_from_semantic_result(&home, "granite quarry", passage_result(messages(31, 31)));

    let state = view(&app);
    let call = state
        .focused_call()
        .map(|call| &state.call_ranges[call])
        .expect("the passage's call is focused");
    assert!(
        viewer_text(&app).contains("cat survey.txt"),
        "the run shows expanded: {}",
        viewer_text(&app)
    );
    assert_eq!(
        (call.input.start_line, state.search_stops.position),
        (state.scroll_offset, StopPosition::Before(1)),
        "the call's first row is at the top, the search before the next stop"
    );
}

#[test]
fn semantic_passage_starting_at_recap_with_thinking_off_shows_recap() {
    let home = ClaudeHome::new();
    let mut records: Vec<Value> = (0..30)
        .map(|second| match second {
            0 => prompt(0, "Survey the granite quarry."),
            second => prompt(second, &format!("filler note {second}")),
        })
        .collect();
    records.push(json!({
        "type": "system",
        "subtype": "away_summary",
        "timestamp": "2026-10-01T12:00:30Z",
        "content": "Goal: finish the survey.\nThe seams run north.",
    }));
    records.extend((31..41).map(|second| prompt(second, &format!("filler note {second}"))));
    home.write_records("recap", &records);

    let (_cache, app) =
        opened_from_semantic_result(&home, "granite quarry", passage_result(messages(31, 31)));

    let state = view(&app);
    let recap_row = state
        .rendered_lines
        .iter()
        .position(|line| line.text().contains("Goal: finish the survey."))
        .unwrap_or_else(|| panic!("the recap shows: {}", viewer_text(&app)));
    assert!(
        state.scroll_offset > 0
            && (state.scroll_offset..=state.scroll_offset + 2).contains(&recap_row),
        "the recap's rows are at the top: row {recap_row}, top {}",
        state.scroll_offset
    );
    assert!(!state.show_thinking, "the thinking mode stays off");
    assert!(
        status_bar(&app).contains("/ words: granite quarry  0/1  "),
        "the bar shows the search before the stop after the recap: {:?}",
        status_bar(&app)
    );
}

#[test]
fn semantic_passage_starting_at_thinking_with_thinking_off_opens_at_reply_text() {
    let home = ClaudeHome::new();
    home.write_records(
        "thinking",
        &[
            prompt(0, "Survey the granite quarry."),
            reply(
                1,
                json!([{"type": "thinking", "thinking": "Plan the cut.", "signature": "a"}]),
            ),
            reply(2, json!([{"type": "text", "text": "The seams run north."}])),
            prompt(3, "Carry on."),
        ],
    );

    let (_cache, app) =
        opened_from_semantic_result(&home, "granite quarry", passage_result(messages(2, 3)));

    assert!(
        focused_message_text(&app).contains("The seams run north."),
        "the reply's text, the passage's first shown record, is focused: {:?}",
        focused_message_text(&app)
    );
    assert!(
        !viewer_text(&app).contains("Plan the cut."),
        "the thinking stays hidden: {}",
        viewer_text(&app)
    );
    assert!(
        status_bar(&app).contains("/ words: granite quarry  0/1  "),
        "the bar shows the search before the stop after the passage: {:?}",
        status_bar(&app)
    );
}

#[test]
fn semantic_passage_is_narrowed_to_list_window() {
    let home = ClaudeHome::new();
    home.write(
        "window",
        10,
        &[
            "map the granite quarry",
            "plan the trip",
            "survey the granite quarry",
        ],
    );
    let from_third_message = TimeFilter {
        after: Some(
            chrono::Utc
                .with_ymd_and_hms(2026, 10, 1, 12, 10, 2)
                .unwrap()
                .with_timezone(&crate::clock::Zone::System),
        ),
        before: None,
    };

    let (_cache, app) = opened_from_semantic_result_in_window(
        &home,
        "granite quarry",
        passage_result(messages(1, 3)),
        from_third_message,
    );

    assert!(
        current_stop_text(&app).contains("survey the granite quarry"),
        "m1..m3 narrowed to the window is m3, which opens at its stop: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn semantic_search_under_list_window_ranks_shows_and_opens_passage_inside_window() {
    use crate::tui::semantic_worker::test_support::{
        NEAREST_PASSAGE_MARK, spawn_marked_passage_worker,
    };
    let home = ClaudeHome::new();
    let passage = |words: &str| format!("{words} {}", "survey notes ".repeat(100));
    home.write(
        "windowed",
        10,
        &[
            &passage(&format!("zircon quarry {NEAREST_PASSAGE_MARK} morning")),
            &passage("zircon quarry afternoon"),
        ],
    );
    let from_second_message = TimeFilter {
        after: Some(
            chrono::Utc
                .with_ymd_and_hms(2026, 10, 1, 12, 10, 1)
                .unwrap()
                .with_timezone(&crate::clock::Zone::System),
        ),
        before: None,
    };
    let (_cache, environment) = caching_environment(&home);
    let rows = cached_rows(&home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.set_list_window(from_second_message);
    app.list_search_mode = ListSearchMode::Semantic;
    let (worker_tx, worker_rx) =
        spawn_marked_passage_worker(Arc::new(crate::clock::TestClock::default()));
    app.semantic_search.worker_tx = Some(worker_tx);
    app.semantic_search.worker_rx = Some(worker_rx);
    type_into(&mut app, "zircon quarry");
    app.dispatch_search();
    receive_until(&mut app, |app| !app.has_search_work_in_flight());

    let ranked = app
        .semantic_result_metadata_for_selection()
        .expect("the session is a semantic result");
    assert_eq!(
        ranked.passage(),
        Some(MessageRange::single(2)),
        "the session ranks by m2, inside the window, not by m1, nearer the query and before it"
    );
    let lines = drawn_list_rows_at(&app, 120);
    assert!(
        lines.iter().any(|line| line.contains("afternoon"))
            && !lines.iter().any(|line| line.contains(NEAREST_PASSAGE_MARK)),
        "the result shows m2's passage: {lines:#?}"
    );
    press(&mut app, KeyCode::Enter);
    assert!(finish_pending_open(&mut app, FRAME_WIDTH));
    finish_view_render(&mut app, VIEWPORT);
    assert!(
        current_stop_text(&app).contains("zircon quarry afternoon"),
        "the session opens at m2's match: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn quoted_only_semantic_result_opens_at_first_stop_of_query() {
    let home = ClaudeHome::new();
    home.write(
        "quoted",
        10,
        &[
            "plan the trip",
            "survey the granite quarry",
            "pack the bags",
        ],
    );
    let (_cache, environment) = caching_environment(&home);
    let rows = cached_rows(&home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.list_search_mode = ListSearchMode::Semantic;
    type_into(&mut app, "\"granite quarry\"");
    app.dispatch_search();
    receive_until(&mut app, |app| !app.has_search_work_in_flight());
    assert_eq!(
        app.semantic_result_metadata_for_selection()
            .map(|metadata| metadata.kind),
        Some(SemanticResultKind::ExactText),
        "the row is an exact match of the quoted-only query"
    );

    press(&mut app, KeyCode::Enter);
    assert!(finish_pending_open(&mut app, FRAME_WIDTH));
    finish_view_render(&mut app, VIEWPORT);

    assert!(
        current_stop_text(&app).contains("survey the granite quarry"),
        "the placeholder m1 doesn't move the open from the query's first stop: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn row_shown_before_semantic_results_opens_at_first_stop_of_query() {
    use super::semantic_test_helpers::connect_semantic_search_channels;
    let home = ClaudeHome::new();
    home.write(
        "lexical",
        10,
        &[
            "plan the trip",
            "survey the granite quarry",
            "pack the bags",
        ],
    );
    let (_cache, environment) = caching_environment(&home);
    let rows = cached_rows(&home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.list_search_mode = ListSearchMode::Semantic;
    let (_request_tx, _request_rx, _response_tx) = connect_semantic_search_channels(&mut app);
    app.semantic_search.results =
        std::collections::HashMap::from([(0, passage_result(messages(1, 1)))]);
    type_into(&mut app, "granite quarry");
    app.dispatch_search();
    receive_until(&mut app, |app| {
        app.shown_results_query.as_deref() == Some("granite quarry")
    });

    press(&mut app, KeyCode::Enter);
    assert!(finish_pending_open(&mut app, FRAME_WIDTH));
    finish_view_render(&mut app, VIEWPORT);

    assert!(
        current_stop_text(&app).contains("survey the granite quarry"),
        "the lexical row opens at the query's first stop, not at an earlier \
         search's passage m1: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn semantic_passage_outside_copy_opens_at_first_stop_of_query() {
    let home = ClaudeHome::new();
    home.write("semantic", 10, &TWO_GRANITE_QUARRIES);

    let (_cache, app) =
        opened_from_semantic_result(&home, "granite quarry", passage_result(messages(9, 9)));

    assert_eq!(view(&app).search_stops.position, StopPosition::On(0));
    assert!(
        current_stop_text(&app).contains("map the granite quarry"),
        "a passage without any message in the copy opens at the query's first stop: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn reload_keeps_position_before_stop() {
    let home = ClaudeHome::new();
    let texts = long_session_with_passage_between_stops();
    let path = home.write(
        "long",
        10,
        &texts.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let (_cache, mut app) =
        opened_from_semantic_result(&home, "granite quarry", passage_result(messages(20, 21)));
    let scroll_offset = view(&app).scroll_offset;

    home.append(&path, 11, "cache the granite quarry");
    super::viewer_refresh_tests::press_refresh(&mut app);
    finish_view_search(&mut app);

    let state = view(&app);
    assert_eq!(
        state.search_stops.stops.len(),
        3,
        "the new message is a stop"
    );
    assert_eq!(
        (state.search_stops.position, state.scroll_offset),
        (StopPosition::Before(1), scroll_offset),
        "the search stays before the stop after the passage, and the view stays"
    );
    assert!(
        status_bar(&app).contains("/ words: granite quarry  0/3  "),
        "the bar counts the new stop and stays before a stop: {:?}",
        status_bar(&app)
    );
}

#[test]
fn esc_clears_carried_search_and_slash_searches_new_query_and_list_keeps_its_query() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());
    let (_cache, mut app) = opened_from_search(&home, "assertNotIn Fix Version");

    press(&mut app, KeyCode::Esc);
    let state = view(&app);
    assert!(
        state.search_mode == ViewSearchMode::Off && state.search_query.is_empty(),
        "Esc clears the search"
    );

    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "pytest");
    press(&mut app, KeyCode::Enter);
    finish_view_search(&mut app);
    assert!(
        current_stop_text(&app).contains("pytest"),
        "the new query's first stop is current: {:?}",
        current_stop_text(&app)
    );
    assert!(status_bar(&app).contains("/ words: pytest  1/"));

    // Esc clears the search, ends message navigation, then leaves.
    for _ in 0..3 {
        press(&mut app, KeyCode::Esc);
    }
    assert!(matches!(app.app_mode(), AppMode::List), "the list shows");
    assert_eq!(
        app.query(),
        "assertNotIn Fix Version",
        "the list keeps its own query"
    );
}

/// The status bar of the frame the app draws `width` columns wide, without
/// trailing spaces.
fn status_bar_at(app: &App, width: u16) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 20)).unwrap();
    terminal
        .draw(|frame| crate::tui::ui::render(frame, app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let y = buffer.area.height - 1;
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// The viewer opened from the list's search for `query`, over a session
/// whose one message contains every word of it.
fn viewer_searching(query: &str) -> (ClaudeHome, TemporaryCacheDirectory, App) {
    let home = ClaudeHome::new();
    home.write(
        "field-notes",
        10,
        &["survey the granite quarry north seam report"],
    );
    let (cache, app) = opened_from_search(&home, query);
    (home, cache, app)
}

#[test]
fn viewer_status_bar_shows_whole_search_at_120_columns() {
    let (_home, _cache, app) = viewer_searching("granite");

    let bar = status_bar_at(&app, 120);

    assert!(
        bar.ends_with("│  / words: granite  1/1  next  Nprev  Shift+Tab exact  Esc clear"),
        "{bar:?}"
    );
}

#[test]
fn viewer_status_bar_drops_exact_toggle_then_truncates_query_at_120_columns() {
    let (_home, _cache, app) = viewer_searching("granite quarry survey north seam report");

    let bar = status_bar_at(&app, 120);

    assert!(
        bar.contains("│  / words: granite quarry")
            && bar.ends_with("…  1/1  next  Nprev  Esc clear")
            && !bar.contains("Shift+Tab"),
        "{bar:?}"
    );
    assert_eq!(bar.chars().count(), 120, "the bar fills the row: {bar:?}");
}

#[test]
fn viewer_status_bar_drops_query_and_keeps_count_and_keys_at_80_columns() {
    let (_home, _cache, app) = viewer_searching("granite");

    let bar = status_bar_at(&app, 80);

    assert!(bar.ends_with("│  1/1  next  Nprev  Esc clear"), "{bar:?}");
}

#[test]
fn slash_opens_search_line_with_carried_query() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());
    let (_cache, mut app) = opened_from_search(&home, "assertNotIn Fix Version");

    press(&mut app, KeyCode::Char('/'));

    let state = view(&app);
    assert_eq!(state.search_mode, ViewSearchMode::Typing);
    assert_eq!(
        state.search_query, "assertNotIn Fix Version",
        "the search line opens with the query for editing"
    );
}

#[test]
fn session_id_lookup_opens_at_top_without_search() {
    const SESSION_ID: &str = "0b9e5f3a-1d2c-4e8f-9a7b-6c5d4e3f2a1b";
    let home = ClaudeHome::new();
    home.write(SESSION_ID, 10, &["start the work", "carry on"]);

    let (_cache, app) = opened_from_search(&home, SESSION_ID);

    let state = view(&app);
    assert!(
        state.search_mode == ViewSearchMode::Off
            && state.search_query.is_empty()
            && state.scroll_offset == 0,
        "the session opens at its top without a search: {:?} {:?}",
        state.search_mode,
        state.search_query
    );
}

/// The list over `home`'s sessions, its search texts read, with `query`
/// typed in its search bar.
fn list_with_query(home: &ClaudeHome, query: &str) -> (TemporaryCacheDirectory, App) {
    let (cache, environment) = caching_environment(home);
    let rows = cached_rows(home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    type_into(&mut app, query);
    receive_until(&mut app, |app| !app.has_search_work_in_flight());
    (cache, app)
}

#[test]
fn each_exact_toggle_form_toggles_quote_in_list_query_and_keeps_cursor_after_same_character() {
    let home = ClaudeHome::new();
    home.write("cache", 10, &["cache rebuild"]);
    for (code, modifiers) in super::viewer_search_tests::EXACT_TOGGLES {
        let (_cache, mut app) = list_with_query(&home, "cache");
        press(&mut app, KeyCode::Left);

        app.handle_key(code, modifiers, VIEWPORT);
        assert_eq!(
            (app.query(), app.cursor_pos()),
            ("\"cache", 5),
            "{code:?} with {modifiers:?} adds the quote, the cursor still before `e`"
        );

        app.handle_key(code, modifiers, VIEWPORT);
        assert_eq!(
            (app.query(), app.cursor_pos()),
            ("cache", 4),
            "{code:?} with {modifiers:?} removes the quote"
        );
    }
}

#[test]
fn exact_toggle_doesnt_change_semantic_query() {
    let home = ClaudeHome::new();
    home.write("cache", 10, &["cache rebuild"]);
    let (_cache, mut app) = list_with_query(&home, "cache");
    app.list_search_mode = ListSearchMode::Semantic;

    for (code, modifiers) in super::viewer_search_tests::EXACT_TOGGLES {
        app.handle_key(code, modifiers, VIEWPORT);
    }

    assert_eq!(app.query(), "cache");
}

#[test]
fn session_growing_while_open_keeps_carried_search_and_its_stop() {
    let home = ClaudeHome::new();
    let path = home.write(
        "growing",
        10,
        &["cache rebuild one", "something else", "cache rebuild two"],
    );
    let (_cache, mut app) = opened_from_search(&home, "cache rebuild");
    press(&mut app, KeyCode::Char('n'));
    finish_view_render(&mut app, VIEWPORT);
    assert!(current_stop_text(&app).contains("cache rebuild two"));

    home.append(&path, 11, "cache rebuild three");
    super::viewer_refresh_tests::press_refresh(&mut app);
    finish_view_search(&mut app);

    let state = view(&app);
    assert!(
        state.search_mode == ViewSearchMode::Active && state.search_query == "cache rebuild",
        "the search stays open"
    );
    assert_eq!(
        state.search_stops.stops.len(),
        3,
        "the new message is a stop"
    );
    assert!(
        current_stop_text(&app).contains("cache rebuild two"),
        "the current stop stays: {:?}",
        current_stop_text(&app)
    );
    assert!(viewer_text(&app).contains("cache rebuild three"));
}

/// A session that reads the test file containing the line the release
/// notes session wrote.
fn reading_release_notes_session() -> Vec<Value> {
    vec![
        prompt(0, "Review the notes test."),
        call(
            1,
            "toolu_read",
            "Read",
            json!({"file_path": "tests/test_release_notes.py"}),
        ),
        result(
            2,
            "toolu_read",
            "    43→        self.assertNotIn(\"Fix Version\", notes)\n",
        ),
    ]
}

/// `home`'s sessions listed over a session cache with `query` typed in the
/// list's search, once its lines and the selected result's counts are found.
fn list_searching(home: &ClaudeHome, query: &str) -> (TemporaryCacheDirectory, App) {
    let (cache, environment) = caching_environment(home);
    let rows = cached_rows(home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    type_into(&mut app, query);
    settle_lines_and_counts(&mut app);
    (cache, app)
}

/// Waits for the list's search, its lines and the selected result's
/// counts, as the TUI's loop receives them.
fn settle_lines_and_counts(app: &mut App) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        app.receive_search_results();
        app.update_selected_counts();
        if !app.has_search_work_in_flight() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the lines and counts are found"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// The lines inside the frame's border, the frame `width` columns wide,
/// without trailing spaces.
fn drawn_list_rows_at(app: &App, width: u16) -> Vec<String> {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 20)).unwrap();
    terminal
        .draw(|frame| crate::tui::ui::render(frame, app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (1..buffer.area.width - 1)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

#[test]
fn list_shows_each_results_line_after_its_origin_and_selected_results_counts() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());
    home.write_records("reading", &reading_release_notes_session());

    let (_cache, mut app) = list_searching(&home, "assertNotIn Fix Version");

    let lines = drawn_list_rows_at(&app, 120);
    let written = " ▌ wrote   + self.assertNotIn(\"Fix Version\", notes)";
    let read = " ▌ read    43→ self.assertNotIn(\"Fix Version\", notes)";
    let written_at = lines
        .iter()
        .position(|line| line.starts_with(written))
        .unwrap_or_else(|| panic!("the edit's line shows after `wrote`: {lines:#?}"));
    let written_row = &lines[written_at];
    let header = &lines[written_at - 1];
    assert!(
        written_row.ends_with("  wrote 1 · said 1")
            && written_row.chars().count() == header.chars().count(),
        "the selected result ends its line with its counts where its header ends, the \
         reply's line counted as said: {written_row:?}"
    );
    assert!(
        lines.iter().any(|line| line == read),
        "the other result shows its line after `read`, without counts: {lines:#?}"
    );

    press(&mut app, KeyCode::Down);
    settle_lines_and_counts(&mut app);
    let lines = drawn_list_rows_at(&app, 120);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(read) && line.ends_with("  read 1"))
            && lines
                .iter()
                .any(|line| line.starts_with(written) && line.trim_end().ends_with("notes)")),
        "the counts move to the selected result: {lines:#?}"
    );
}

/// `home`'s sessions listed over a session cache with `query` typed in the
/// list's search, once its results show. The lines found after the results
/// and the selected result's counts wait in the returned [`HeldFinds`].
fn list_holding_finds(
    home: &ClaudeHome,
    query: &str,
) -> (TemporaryCacheDirectory, App, list_lines::HeldFinds) {
    let (cache, environment) = caching_environment(home);
    let rows = cached_rows(home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    let held = app.hold_list_finds();
    type_into(&mut app, query);
    receive_until(&mut app, |app| app.search_started_at.is_none());
    app.update_selected_counts();
    (cache, app, held)
}

/// The rows the list draws at 80 and at 120 columns.
fn drawn_list_rows_at_both_widths(app: &App) -> [Vec<String>; 2] {
    [drawn_list_rows_at(app, 80), drawn_list_rows_at(app, 120)]
}

#[test]
fn selected_results_counts_show_spinner_after_spinner_delay_until_they_arrive() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());
    let (_cache, mut app, held) = list_holding_finds(&home, "assertNotIn Fix Version");
    let line = " ▌ wrote   + self.assertNotIn(\"Fix Version\", notes)";

    let before_delay = drawn_list_rows_at_both_widths(&app);
    app.clock().sleep(SPINNER_DELAY);
    let after_delay = drawn_list_rows_at_both_widths(&app);
    held.hand_on_counts();
    app.update_selected_counts();
    let arrived = drawn_list_rows_at_both_widths(&app);

    for (lines, width) in before_delay.iter().zip([80, 120]) {
        assert!(
            lines.iter().any(|row| row == line),
            "before the delay, nothing shows where the counts go at {width} columns: \
             {lines:#?}"
        );
    }
    for (lines, width) in after_delay.iter().zip([80, 120]) {
        assert!(
            has_row_ending_with_its_header(lines, line, "⠙"),
            "after the delay, the spinner shows where the counts go at {width} columns: \
             {lines:#?}"
        );
    }
    for (lines, width) in arrived.iter().zip([80, 120]) {
        assert!(
            has_row_ending_with_its_header(lines, line, "wrote 1 · said 1"),
            "the counts replace the spinner at {width} columns: {lines:#?}"
        );
    }
}

#[test]
fn counts_of_result_no_longer_selected_dont_show_on_the_selected_result() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());
    home.write_records("reading", &reading_release_notes_session());
    let (_cache, mut app, held) = list_holding_finds(&home, "assertNotIn Fix Version");
    let read = " ▌ read    43→ self.assertNotIn(\"Fix Version\", notes)";
    let first_results_counts = held.take_counts();
    press(&mut app, KeyCode::Down);
    app.update_selected_counts();

    held.hand_on(first_results_counts);
    app.update_selected_counts();
    let after_earlier_counts = drawn_list_rows_at(&app, 120);
    held.hand_on_counts();
    app.update_selected_counts();
    let after_own_counts = drawn_list_rows_at(&app, 120);

    assert!(
        after_earlier_counts.iter().any(|row| row == read),
        "the counts of the result selected before don't show on the selected result: \
         {after_earlier_counts:#?}"
    );
    assert!(
        after_own_counts
            .iter()
            .any(|row| row.starts_with(read) && row.ends_with("  read 1")),
        "the selected result's own counts show: {after_own_counts:#?}"
    );
}

#[test]
fn panic_on_counts_thread_resumes_where_counts_are_received() {
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());
    home.write_records("reading", &reading_release_notes_session());
    let (_cache, mut app) = list_searching(&home, "assertNotIn Fix Version");
    app.count_stops_with(super::stop_counts::StopCountsWorker::spawn_with(Box::new(
        |_, _, _| panic!("the count panicked"),
    )));
    press(&mut app, KeyCode::Down);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let resumed = loop {
        let updated = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            app.update_selected_counts();
        }));
        if let Err(panic) = updated {
            break panic;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the count's panic resumes on the drawing thread"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    };

    assert_eq!(
        resumed.downcast_ref::<&str>(),
        Some(&"the count panicked"),
        "the panic that resumes is the count's"
    );
}

#[test]
fn tick_that_leaves_tui_stops_running_count_before_runtime_finishes() {
    use crate::tui::runtime::{Runtime, Tick};
    const ARRIVAL_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
    let home = ClaudeHome::new();
    home.write_records("release-notes", &release_notes_session());
    home.write_records("reading", &reading_release_notes_session());
    let (_cache, mut app) = list_searching(&home, "assertNotIn Fix Version");
    let (started_to_test, started) = mpsc::channel();
    let (stopped_to_test, stopped) = mpsc::channel();
    app.count_stops_with(super::stop_counts::StopCountsWorker::spawn_with(Box::new(
        move |_, _, keep_going| {
            let _ = started_to_test.send(());
            while keep_going() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let _ = stopped_to_test.send(());
            None
        },
    )));
    press(&mut app, KeyCode::Down);
    app.update_selected_counts();
    started
        .recv_timeout(ARRIVAL_LIMIT)
        .expect("the count starts");
    let environment = app.environment.clone();
    let mut runtime = Runtime::single_file(app, environment);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    let mut ctrl_c = Some(vec![crossterm::event::Event::Key(
        crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    )]);

    let tick = runtime
        .tick(&mut terminal, &mut |_| {
            Ok(ctrl_c.take().unwrap_or_default())
        })
        .unwrap();

    assert!(matches!(tick, Tick::Exit(_)), "Ctrl+C leaves the TUI");
    assert_eq!(
        stopped.recv_timeout(ARRIVAL_LIMIT),
        Ok(()),
        "the running count stops before the runtime finishes"
    );
}

#[test]
fn row_waiting_for_its_line_shows_spinner_in_its_label_slot_after_spinner_delay() {
    let home = ClaudeHome::new();
    home.write(
        "spread",
        10,
        &["rename the granite seam", "survey the quarry"],
    );
    home.write_records(
        "header",
        &[
            json!({"type": "summary", "summary": "Granite quarry seam notes", "leafUuid": "leaf"}),
            prompt(0, "start the work"),
            reply(1, json!([{"type": "text", "text": "Started."}])),
        ],
    );
    let (_cache, mut app, held) = list_holding_finds(&home, "granite quarry seam");

    let before_delay = drawn_list_rows_at_both_widths(&app);
    app.clock().sleep(SPINNER_DELAY);
    let after_delay = drawn_list_rows_at_both_widths(&app);
    held.hand_on_lines(&app);
    app.receive_search_results();
    app.update_selected_counts();
    let arrived = drawn_list_rows_at_both_widths(&app);

    let excerpt = "rename the granite seam ... survey the quarry";
    let header_only = " ▌ Granite quarry seam notes start the work";
    let states = [
        (
            before_delay,
            format!(" ▌         {excerpt}"),
            "before the delay",
        ),
        (
            after_delay,
            format!(" ▌ ⠙       {excerpt}"),
            "after the delay",
        ),
        (
            arrived,
            " ▌ said    rename the granite seam".to_owned(),
            "on arrival",
        ),
    ];
    for (frames, row, state) in states {
        for (lines, width) in frames.iter().zip([80, 120]) {
            assert!(
                lines.contains(&row),
                "{state}, the row's line or excerpt shows after its label slot at {width} \
                 columns: {lines:#?}"
            );
            assert!(
                lines.iter().any(|line| line.starts_with(header_only)),
                "{state}, the header-only match shows its excerpt without a label slot at \
                 {width} columns: {lines:#?}"
            );
        }
    }
}

/// True when a row of `lines` is `start`, blank columns, then `end` in the
/// header's last columns.
fn has_row_ending_with_its_header(lines: &[String], start: &str, end: &str) -> bool {
    lines.windows(2).any(|pair| {
        let [header, row] = pair else {
            return false;
        };
        let blank = header
            .chars()
            .count()
            .saturating_sub(start.chars().count() + end.chars().count());
        *row == format!("{start}{}{end}", " ".repeat(blank))
    })
}

#[test]
fn list_line_at_narrow_width_is_truncated_around_its_terms() {
    let home = ClaudeHome::new();
    home.write(
        "long",
        10,
        &[&format!(
            "{} the granite quarry {}",
            "preface ".repeat(20),
            "appendix ".repeat(20)
        )],
    );

    let (_cache, app) = list_searching(&home, "granite quarry");

    let lines = drawn_list_rows_at(&app, 50);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(" ▌ said    …") && line.contains("granite quarry")),
        "the line shows its terms with the text around them: {lines:#?}"
    );
}

#[test]
fn list_line_of_session_without_line_of_every_term_contains_the_most_terms() {
    let home = ClaudeHome::new();
    home.write(
        "spread",
        10,
        &["rename the granite seam", "survey the quarry"],
    );

    let (_cache, app) = list_searching(&home, "granite quarry seam");

    let lines = drawn_list_rows_at(&app, 100);
    assert!(
        lines.iter().any(
            |line| line.starts_with(" ▌ said    rename the granite seam  ")
                && line.ends_with("said 1")
        ),
        "the line with two of the three words shows, and the one stop is counted: {lines:#?}"
    );
}

#[test]
fn list_shows_header_only_match_without_a_line() {
    let home = ClaudeHome::new();
    home.write_records(
        "header",
        &[
            json!({"type": "summary", "summary": "Quarry survey notes", "leafUuid": "leaf"}),
            prompt(0, "start the work"),
            reply(1, json!([{"type": "text", "text": "Started."}])),
        ],
    );

    let (_cache, app) = list_searching(&home, "quarry");

    let lines = drawn_list_rows_at(&app, 100);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(" ▌ Quarry survey notes start the work")),
        "the summary and the first prompt show without an origin: {lines:#?}"
    );
}

#[test]
fn lexical_search_under_list_window_finds_shows_and_opens_messages_inside_it() {
    let home = ClaudeHome::new();
    home.write(
        "outside",
        10,
        &["map the granite quarry", "plan the trip", "pack the bags"],
    );
    home.write("inside", 10, &TWO_GRANITE_QUARRIES);
    // From each session's third message, written two seconds after its first.
    let from_third_messages = TimeFilter {
        after: Some(
            chrono::Utc
                .with_ymd_and_hms(2026, 10, 1, 12, 10, 2)
                .unwrap()
                .with_timezone(&crate::clock::Zone::System),
        ),
        before: None,
    };
    let (_cache, environment) = caching_environment(&home);
    let rows = cached_rows(&home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.set_list_window(from_third_messages);
    type_into(&mut app, "granite quarry");
    settle_lines_and_counts(&mut app);

    let listed = app
        .filtered
        .iter()
        .map(|&index| {
            app.conversations[index]
                .path
                .file_stem()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        ["inside"],
        "the session matching before the window alone isn't listed"
    );
    let lines = drawn_list_rows_at(&app, 120);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(" ▌ said    survey the granite quarry")),
        "the line is m3's, inside the window, not m1's: {lines:#?}"
    );
    press(&mut app, KeyCode::Enter);
    assert!(finish_pending_open(&mut app, FRAME_WIDTH));
    finish_view_render(&mut app, VIEWPORT);
    assert!(
        current_stop_text(&app).contains("survey the granite quarry"),
        "the session opens at m3's stop: {:?}",
        current_stop_text(&app)
    );
}

/// 1 October 2026 at 12:MM:SS UTC, in this machine's zone.
fn october_1_at(minute: u32, second: u32) -> chrono::DateTime<crate::clock::Zone> {
    chrono::Utc
        .with_ymd_and_hms(2026, 10, 1, 12, minute, second)
        .unwrap()
        .with_timezone(&crate::clock::Zone::System)
}

#[test]
fn lexical_result_opens_at_stop_inside_window_not_between_its_runs() {
    let home = ClaudeHome::new();
    home.write_records(
        "runs",
        &[
            prompt(0, "map the granite quarry"),
            prompt(10, "plan the trip"),
            prompt(50, "survey the granite quarry"),
            prompt(20, "check the granite quarry"),
        ],
    );
    // m2 and m4 are inside the window; m3, between them, is after it.
    let window = TimeFilter {
        after: Some(october_1_at(0, 10)),
        before: Some(october_1_at(0, 30)),
    };
    let (_cache, environment) = caching_environment(&home);
    let rows = cached_rows(&home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.set_list_window(window);
    type_into(&mut app, "granite quarry");
    settle_lines_and_counts(&mut app);
    assert_eq!(
        app.searchable[0]
            .messages_inside_window()
            .map(|runs| runs.to_vec()),
        Some(vec![MessageRange::single(2), MessageRange::single(4)]),
        "the window contains two runs of the session's messages"
    );

    press(&mut app, KeyCode::Enter);
    assert!(finish_pending_open(&mut app, FRAME_WIDTH));
    finish_view_render(&mut app, VIEWPORT);
    assert!(
        current_stop_text(&app).contains("check the granite quarry"),
        "the session opens at m4's stop, not at m3's outside the window: {:?}",
        current_stop_text(&app)
    );
}

/// `home`'s sessions listed over a session cache under the list's window
/// from `after` on, with `query` typed, once its lines and counts are found.
fn list_searching_from(
    home: &ClaudeHome,
    after: chrono::DateTime<crate::clock::Zone>,
    query: &str,
) -> (TemporaryCacheDirectory, App) {
    let (cache, environment) = caching_environment(home);
    let rows = cached_rows(home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.set_list_window(TimeFilter {
        after: Some(after),
        before: None,
    });
    type_into(&mut app, query);
    settle_lines_and_counts(&mut app);
    (cache, app)
}

/// Enter on the selected result, with the viewer shown.
fn open_selected_result(app: &mut App) {
    press(app, KeyCode::Enter);
    assert!(finish_pending_open(app, FRAME_WIDTH));
    finish_view_render(app, VIEWPORT);
}

/// The output of `agent <args>` over `home`'s sessions, run on a thread of
/// its own: the test's thread is the TUI's drawing thread, which doesn't
/// open the session cache's waiting reader.
fn agent_output(home: &ClaudeHome, args: &[&str]) -> String {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                crate::agent::service::AgentService::new(home.environment())
                    .execute(crate::agent::test_support::agent_command(args))
                    .unwrap()
            })
            .join()
            .unwrap()
    })
}

/// The output of `agent search <query> --after <after>` over `home`'s
/// sessions.
fn agent_search_from(
    home: &ClaudeHome,
    after: chrono::DateTime<crate::clock::Zone>,
    query: &str,
) -> String {
    let after = after.format("%Y-%m-%dT%H:%M:%S").to_string();
    agent_output(home, &["search", query, "--after", &after])
}

/// The `ref=` of the first `read` recipe of `output`, an `agent search`.
fn first_recipe_ref(output: &str) -> &str {
    output
        .lines()
        .find(|line| line.starts_with("read ref="))
        .and_then(|recipe| crate::agent::test_support::atom(recipe, "ref"))
        .unwrap_or_else(|| panic!("the output has a `read` recipe:\n{output}"))
}

/// The ref of `recipe_ref`'s first message: the ref with the end of its
/// range cut off.
fn first_message_of(recipe_ref: &str) -> &str {
    recipe_ref
        .split_once("..")
        .map_or(recipe_ref, |(first, _)| first)
}

#[test]
fn summary_match_with_only_subagent_messages_inside_window_is_printed_where_list_opens() {
    let home = ClaudeHome::new();
    let transcript = home.write_records(
        "surveyed",
        &[
            json!({"type": "summary", "summary": "Granite quarry survey", "leafUuid": "leaf"}),
            prompt(0, "start the work"),
            reply(1, json!([{"type": "text", "text": "Started."}])),
        ],
    );
    home.write_subagent(
        &transcript,
        "explore",
        10,
        &["map the site", "note the samples"],
    );
    let after = october_1_at(5, 0);

    let (_cache, mut app) = list_searching_from(&home, after, "granite");
    assert_eq!(app.filtered.len(), 1, "the list shows the session");
    let lines = drawn_list_rows_at(&app, 100);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(" ▌ Granite quarry survey map the site")),
        "the row shows the sub-agent's first message inside the window: {lines:#?}"
    );
    open_selected_result(&mut app);
    let output = agent_search_from(&home, after, "granite");

    assert!(
        focused_message_text(&app).contains("map the site"),
        "the list opens at the sub-agent's first message inside the window: {:?}",
        focused_message_text(&app)
    );
    assert!(
        output.contains(" hits=0 total=0 matched-in=summary : Granite quarry survey\n"),
        "agent search prints the session matched in its summary: {output}"
    );
    let recipe_ref = first_recipe_ref(&output);
    assert!(
        recipe_ref.ends_with(":s1:m1..m2"),
        "the recipe reads the sub-agent's messages inside the window: {output}"
    );
    let first_message = agent_output(&home, &["read", first_message_of(recipe_ref)]);
    assert!(
        first_message.contains("map the site") && !first_message.contains("note the samples"),
        "the recipe's first message is the one the list opens at: {first_message}"
    );
}

#[test]
fn summary_match_with_subagent_then_own_message_inside_window_opens_at_own_with_thinking_shown() {
    let home = ClaudeHome::new();
    let transcript = home.write_records(
        "surveyed",
        &[
            json!({"type": "summary", "summary": "Granite quarry survey", "leafUuid": "leaf"}),
            prompt(0, "start the work"),
            reply(1, json!([{"type": "text", "text": "Started."}])),
            json!({
                "type": "user",
                "timestamp": "2026-10-01T12:20:00Z",
                "message": {"role": "user", "content": "check the samples"},
            }),
        ],
    );
    home.write_subagent(
        &transcript,
        "explore",
        10,
        &["map the site", "note the samples"],
    );
    let after = october_1_at(5, 0);

    let (_cache, mut app) = list_searching_from(&home, after, "granite");
    let lines = drawn_list_rows_at(&app, 100);
    app.show_thinking = true;
    open_selected_result(&mut app);
    let output = agent_search_from(&home, after, "granite");

    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(" ▌ Granite quarry survey check the samples")),
        "the row shows the session's own first message inside the window: {lines:#?}"
    );
    assert!(
        first_recipe_ref(&output).ends_with(":m3"),
        "the recipe reads the session's own m3: {output}"
    );
    assert!(
        view(&app).show_thinking,
        "the viewer shows sub-agents' messages"
    );
    assert!(
        focused_message_text(&app).contains("check the samples"),
        "the list opens at the session's own message, not the sub-agent's before it: {:?}",
        focused_message_text(&app)
    );
}

#[test]
fn most_terms_line_inside_window_is_where_list_opens_and_agent_search_hits() {
    let home = ClaudeHome::new();
    home.write(
        "spread",
        10,
        &[
            "survey the granite quarry",
            "plan the trip",
            "map the granite site",
            "check the quarry",
        ],
    );
    // From the second message on: the line of both words is before it.
    let after = october_1_at(10, 1);

    let (_cache, mut app) = list_searching_from(&home, after, "granite quarry");
    assert!(
        drawn_list_rows_at(&app, 120)
            .iter()
            .any(|line| line.starts_with(" ▌ said    map the granite site")),
        "the row shows m3's line, the first inside the window with the most words: {:#?}",
        drawn_list_rows_at(&app, 120)
    );
    open_selected_result(&mut app);
    let output = agent_search_from(&home, after, "granite quarry");

    assert!(
        focused_message_text(&app).contains("map the granite site"),
        "the list opens at the row's line, not at the window's first message: {:?}",
        focused_message_text(&app)
    );
    assert_eq!(
        view(&app).search_stops.position,
        StopPosition::Before(1),
        "the search is after m1's stop, the session's one stop"
    );
    assert!(
        status_bar(&app).contains("/ words: granite quarry  0/1  "),
        "the bar shows the search before a stop: {:?}",
        status_bar(&app)
    );
    assert!(
        output.lines().any(|line| line.starts_with("hit ")
            && line.contains(" terms=1/2 ")
            && line.ends_with(" | map the granite site")),
        "agent search hits the line the row shows: {output}"
    );
    let hit = output
        .lines()
        .find(|line| line.starts_with("read ref="))
        .and_then(|recipe| crate::agent::test_support::atom(recipe, "hit"));
    assert_eq!(
        hit,
        Some("m3"),
        "the hit is m3, the message the list opens at: {output}"
    );
}

/// A session whose window holds two runs, m2 and m4, opened at m4's line
/// "map the granite site": the query's stops are m1, m3 and m5, and m3's is
/// between the runs.
fn opened_at_line_after_stop_between_runs(home: &ClaudeHome) -> (TemporaryCacheDirectory, App) {
    home.write_records(
        "runs",
        &[
            prompt(0, "survey the granite quarry"),
            prompt(10, "plan the trip"),
            prompt(50, "check the granite quarry"),
            prompt(20, "map the granite site\nreach the quarry"),
            prompt(55, "test the granite quarry"),
        ],
    );
    let (cache, environment) = caching_environment(home);
    let rows = cached_rows(home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.set_list_window(TimeFilter {
        after: Some(october_1_at(0, 10)),
        before: Some(october_1_at(0, 30)),
    });
    type_into(&mut app, "granite quarry");
    settle_lines_and_counts(&mut app);
    open_selected_result(&mut app);
    assert!(
        focused_message_text(&app).contains("map the granite site"),
        "the session opens at m4's line: {:?}",
        focused_message_text(&app)
    );
    (cache, app)
}

#[test]
fn next_match_from_most_terms_line_goes_to_first_stop_after_the_line() {
    let home = ClaudeHome::new();
    let (_cache, mut app) = opened_at_line_after_stop_between_runs(&home);

    press(&mut app, KeyCode::Char('n'));
    finish_view_render(&mut app, VIEWPORT);

    assert!(
        current_stop_text(&app).contains("test the granite quarry"),
        "`n` goes to m5's stop, after the line, not to m3's between the runs: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn previous_match_from_most_terms_line_goes_to_stop_between_runs() {
    let home = ClaudeHome::new();
    let (_cache, mut app) = opened_at_line_after_stop_between_runs(&home);

    press(&mut app, KeyCode::Char('N'));
    finish_view_render(&mut app, VIEWPORT);

    assert!(
        current_stop_text(&app).contains("check the granite quarry"),
        "`N` goes to m3's stop, between the runs, not to m1's before them: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn most_terms_line_below_screen_in_long_message_opens_on_screen() {
    let home = ClaudeHome::new();
    let steps = (1..=40)
        .map(|step| format!("step {step}"))
        .collect::<Vec<_>>()
        .join("\n");
    let long = format!("{steps}\nmap the granite site");
    home.write(
        "long",
        10,
        &["survey the granite quarry", &long, "check the quarry"],
    );
    let after = october_1_at(10, 1);

    let (_cache, mut app) = list_searching_from(&home, after, "granite quarry");
    open_selected_result(&mut app);

    let state = view(&app);
    let screen = state.scroll_offset..(state.scroll_offset + VIEWPORT).min(state.total_lines);
    let shown = state.rendered_lines[screen]
        .iter()
        .map(|line| line.text())
        .collect::<Vec<_>>();
    assert!(
        shown.iter().any(|row| row.contains("map the granite site")),
        "the line 40 rows into its message shows: {shown:#?}"
    );
    assert_eq!(state.search_stops.position, StopPosition::Before(1));
}

/// A session whose one line containing both words of `granite quarry`, m1,
/// is before the window from second 5 on, and whose tool output inside it,
/// 100 lines long, has "map the granite site" at line `line`, the first
/// line by precedence containing the most terms. Its row is opened from
/// the list under that window; returns the rows on the screen, and
/// `agent search`'s output.
fn opened_at_line_of_tool_output(
    home: &ClaudeHome,
    line: usize,
) -> (TemporaryCacheDirectory, App, Vec<String>, String) {
    let output: String = (1..=100)
        .map(|number| match number {
            number if number == line => "map the granite site\n".to_owned(),
            62 => "reach the quarry\n".to_owned(),
            number => format!("line {number}\n"),
        })
        .collect();
    home.write_records(
        "truncated",
        &[
            prompt(0, "survey the granite quarry"),
            call(
                10,
                "toolu_cat",
                "Bash",
                json!({"command": "cat survey.log"}),
            ),
            result(11, "toolu_cat", &output),
            reply(12, json!([{"type": "text", "text": "Mapped."}])),
        ],
    );
    let after = october_1_at(0, 5);

    let (cache, mut app) = list_searching_from(home, after, "granite quarry");
    open_selected_result(&mut app);
    let output = agent_search_from(home, after, "granite quarry");
    let state = view(&app);
    let screen = state.scroll_offset..(state.scroll_offset + VIEWPORT).min(state.total_lines);
    let shown = state.rendered_lines[screen]
        .iter()
        .map(|line| line.text().to_owned())
        .collect::<Vec<_>>();
    (cache, app, shown, output)
}

#[test]
fn most_terms_line_in_truncated_output_opens_with_output_whole_and_line_on_screen() {
    let home = ClaudeHome::new();
    let (_cache, app, shown, output) = opened_at_line_of_tool_output(&home, 60);

    let state = view(&app);
    assert!(
        output.lines().any(|line| line.starts_with("hit ")
            && line.contains(" terms=1/2 ")
            && line.ends_with("map the granite site")),
        "agent search hits the line the list opens at: {output}"
    );
    assert!(
        viewer_text(&app).contains("line 100"),
        "the output shows whole: {}",
        viewer_text(&app)
    );
    assert!(
        shown.iter().any(|row| row.contains("map the granite site")),
        "the line 60 rows into the output shows: {shown:#?}"
    );
    assert_eq!(
        state.search_stops.position,
        StopPosition::Before(1),
        "the search is after m1's stop, the session's one stop"
    );
}

#[test]
fn most_terms_line_in_truncated_outputs_shown_rows_keeps_output_truncated() {
    let home = ClaudeHome::new();
    let (_cache, app, shown, _) = opened_at_line_of_tool_output(&home, 2);

    let text = viewer_text(&app);
    assert!(
        text.contains("more lines...") && !text.contains("line 100"),
        "the output stays truncated: {text}"
    );
    assert!(
        shown.iter().any(|row| row.contains("map the granite site")),
        "the output's second line shows: {shown:#?}"
    );
}

#[test]
fn summary_match_shows_window_first_message_where_list_opens_and_agent_search_reads() {
    let home = ClaudeHome::new();
    home.write_records(
        "header",
        &[
            json!({"type": "summary", "summary": "Quarry survey notes", "leafUuid": "leaf"}),
            prompt(0, "start the work"),
            reply(1, json!([{"type": "text", "text": "Started."}])),
            prompt(10, "check the samples"),
        ],
    );
    let after = october_1_at(0, 5);

    let (_cache, mut app) = list_searching_from(&home, after, "quarry");
    let lines = drawn_list_rows_at(&app, 100);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(" ▌ Quarry survey notes check the samples")),
        "the summary and the window's first message show, not the first prompt: {lines:#?}"
    );
    open_selected_result(&mut app);
    let output = agent_search_from(&home, after, "quarry");

    assert!(
        focused_message_text(&app).contains("check the samples"),
        "the list opens at the message the row shows: {:?}",
        focused_message_text(&app)
    );
    let recipe_ref = first_recipe_ref(&output);
    assert!(
        recipe_ref.ends_with(":m3"),
        "the recipe reads m3, the message the row shows: {output}"
    );
    let first_message = agent_output(&home, &["read", first_message_of(recipe_ref)]);
    assert!(
        first_message.contains("check the samples"),
        "the recipe's message is the one the row shows: {first_message}"
    );
}

#[test]
fn project_match_of_cached_row_without_texts_in_memory_shows_its_preview_under_window() {
    let home = ClaudeHome::new();
    home.write_in(
        "-tmp-quarry",
        "survey",
        10,
        &["plan the trip", "pack the bags"],
    );
    let (_cache, environment) = caching_environment(&home);
    let rows = cached_rows(&home, &environment);
    let row = &rows[0];
    assert!(
        row.cached_session.is_some() && row.full_text.is_empty(),
        "the row is cached, its texts not held"
    );
    let messages = row.message_times.ranges_within(&TimeFilter {
        after: Some(october_1_at(10, 1)),
        before: None,
    });

    let evidence = crate::search::evidence::build_lexical_evidence(
        row,
        None,
        Some(&messages),
        &crate::search::query::ParsedQuery::parse("quarry"),
    )
    .expect("evidence under a window is built for its preview");

    assert!(
        !row.preview.is_empty() && evidence.preview(row) == row.preview,
        "the row shows its preview, not a blank line: {:?}",
        evidence.preview(row)
    );
}

#[test]
fn quoted_project_match_under_window_doesnt_show_phrase_from_before_window() {
    let home = ClaudeHome::new();
    home.write_in(
        "-tmp-quarry",
        "survey",
        10,
        &["survey the quarry", "plan the trip", "pack the bags"],
    );
    let after = october_1_at(10, 1);
    let output = agent_search_from(&home, after, "\"quarry\"");
    let (_cache, environment) = caching_environment(&home);

    assert!(
        output.contains(" hits=0 ") && !output.lines().any(|line| line.starts_with("hit ")),
        "agent search doesn't print a line containing the phrase: {output}"
    );
    assert!(
        first_recipe_ref(&output).ends_with(":m2..m3"),
        "the recipe reads the messages inside the window: {output}"
    );
    for (path, rows) in cached_and_parsed_rows(&home, &environment, "survey the quarry") {
        let mut app = app_reading(rows, environment.clone());
        receive_until(&mut app, |app| !app.is_reading_search_texts());
        app.set_list_window(TimeFilter {
            after: Some(after),
            before: None,
        });
        type_into(&mut app, "\"quarry\"");
        settle_lines_and_counts(&mut app);
        let lines = drawn_list_rows_at(&app, 100);

        assert_eq!(app.filtered.len(), 1, "{path}: the list shows the session");
        assert!(
            lines.iter().any(|line| line.contains("plan the trip"))
                && !lines.iter().any(|line| line.contains("survey the quarry")),
            "{path}: the row shows m2, the window's first message, and doesn't show m1's \
             phrase before the window: {lines:#?}"
        );
    }
}

/// `home`'s one session as a cached row, and as a row not in the session
/// cache: the cached copy read, its texts in memory. Each with its path's
/// name.
fn cached_and_parsed_rows(
    home: &ClaudeHome,
    environment: &Environment,
    phrase_before_window: &str,
) -> [(&'static str, Vec<Conversation>); 2] {
    let cached = cached_rows(home, environment);
    let parsed = cached[0]
        .load_held_content()
        .expect("the cached copy is read")
        .row
        .into_owned();
    assert!(
        parsed.cached_session.is_none(),
        "the copy read is not in the session cache"
    );
    assert!(
        parsed.full_text.contains(phrase_before_window),
        "the copy read contains m1's phrase: {:?}",
        parsed.full_text
    );
    [
        ("cached", cached),
        ("not in the session cache", vec![parsed]),
    ]
}

#[test]
fn semantic_result_under_window_shows_quoted_phrase_from_inside_window() {
    use super::semantic_test_helpers::{
        connect_semantic_search_channels, send_semantic_complete_response,
        test_semantic_metadata_of_passage,
    };
    let home = ClaudeHome::new();
    home.write(
        "quoted",
        10,
        &[
            "map the granite quarry",
            "plan the trip",
            "survey the granite quarry",
        ],
    );
    let after = october_1_at(10, 1);
    let (_cache, environment) = caching_environment(&home);

    for (path, rows) in cached_and_parsed_rows(&home, &environment, "map the granite quarry") {
        let mut app = app_reading(rows, environment.clone());
        receive_until(&mut app, |app| !app.is_reading_search_texts());
        app.set_list_window(TimeFilter {
            after: Some(after),
            before: None,
        });
        app.list_search_mode = ListSearchMode::Semantic;
        let (_request_tx, _request_rx, response_tx) = connect_semantic_search_channels(&mut app);
        type_into(&mut app, "survey \"granite quarry\"");
        app.dispatch_search();
        receive_until(&mut app, |app| app.lexical_evidence(0).is_some());
        send_semantic_complete_response(
            &response_tx,
            app.search_generation(),
            vec![0],
            std::collections::HashMap::from([(
                0,
                test_semantic_metadata_of_passage(0, "plan the trip", messages(2, 2)),
            )]),
            SemanticProgress::Complete,
        );
        receive_until(&mut app, |app| !app.has_search_work_in_flight());
        let lines = drawn_list_rows_at(&app, 100);

        assert!(
            lines.iter().any(|line| line.contains("plan the trip")),
            "{path}: the row shows its passage, without the phrase: {lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("survey the granite quarry"))
                && !lines
                    .iter()
                    .any(|line| line.contains("map the granite quarry")),
            "{path}: the context line shows m3's phrase, inside the window, not m1's \
             before it: {lines:#?}"
        );
    }
}

#[test]
fn quoted_only_semantic_result_under_list_window_opens_at_stop_inside_it() {
    let home = ClaudeHome::new();
    home.write(
        "quoted",
        10,
        &[
            "survey the granite quarry",
            "plan the trip",
            "map the granite quarry",
        ],
    );
    let (_cache, environment) = caching_environment(&home);
    let rows = cached_rows(&home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.set_list_window(TimeFilter {
        after: Some(october_1_at(10, 2)),
        before: None,
    });
    app.list_search_mode = ListSearchMode::Semantic;
    type_into(&mut app, "\"granite quarry\"");
    app.dispatch_search();
    receive_until(&mut app, |app| !app.has_search_work_in_flight());

    press(&mut app, KeyCode::Enter);
    assert!(finish_pending_open(&mut app, FRAME_WIDTH));
    finish_view_render(&mut app, VIEWPORT);
    assert!(
        current_stop_text(&app).contains("map the granite quarry"),
        "the session opens at m3's stop, inside the window, not at m1's: {:?}",
        current_stop_text(&app)
    );
}

#[test]
fn quoted_only_semantic_result_under_list_window_shows_phrases_message_not_first_prompt() {
    let home = ClaudeHome::new();
    home.write(
        "quoted",
        10,
        &[
            "plan the trip",
            "survey the granite quarry",
            "pack the bags",
        ],
    );
    let (_cache, environment) = caching_environment(&home);
    let rows = cached_rows(&home, &environment);
    let mut app = app_reading(rows, environment);
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.set_list_window(TimeFilter {
        after: Some(october_1_at(10, 1)),
        before: None,
    });
    app.list_search_mode = ListSearchMode::Semantic;
    type_into(&mut app, "\"granite quarry\"");
    app.dispatch_search();
    receive_until(&mut app, |app| !app.has_search_work_in_flight());

    let preview = app
        .semantic_result_metadata_for_selection()
        .map(|metadata| metadata.explanation.evidence_preview.clone());
    assert_eq!(
        preview.as_deref(),
        Some("survey the granite quarry"),
        "the row shows m2, the phrase's message inside the window, not m1 before it"
    );
}
