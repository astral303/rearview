//! Message navigation inside a tool call: `→` focuses its invocation, `J`/`K`
//! step between the invocation and the result, `←` returns to the call, and
//! `y` copies the focused part.

use super::claude_home::ClaudeHome;
use super::interaction_tests::{
    app_with_tool_conversation, copied_by, copied_during, press, record_copied_text,
    search_view_for,
};
use super::refresh_tests::serve_session_refresh;
use super::test_waits::{finish_pending_view_reload, finish_view_render};
use super::viewer_refresh_tests::{tool_run_lines, user_line, viewer_on, write_lines};
use super::*;
use crate::tui::viewer::CallPart;

const RUN_MESSAGE: usize = 1;

const SHELL_COMMAND: &str = "python -m pytest -q";
const SHELL_RESULT: &str = "..............  [100%]\n14 passed in 0.41s";
const WRITTEN_CONTENT: &str = "# Release 1.4\n\n- one fix\n";

fn tool_calls(calls: &[(&str, &str, serde_json::Value)]) -> String {
    let content: Vec<serde_json::Value> = calls
        .iter()
        .map(|(id, name, input)| {
            serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": input})
        })
        .collect();
    serde_json::json!({"type": "assistant", "timestamp": "2024-01-01T00:00:01Z",
        "message": {"role": "assistant", "content": content}})
    .to_string()
}

fn tool_results(results: &[(&str, &str)]) -> String {
    let content: Vec<serde_json::Value> = results
        .iter()
        .map(|(id, text)| {
            serde_json::json!({"type": "tool_result", "tool_use_id": id, "content": text})
        })
        .collect();
    serde_json::json!({"type": "user", "message": {"role": "user", "content": content}}).to_string()
}

/// The viewer in summary mode on `intro`, a run of `run_lines`, and `outro`,
/// the run expanded and its first call focused.
fn app_on_first_call(dir: &tempfile::TempDir, run_lines: Vec<String>) -> App {
    let path = dir.path().join("run.jsonl");
    let mut lines = vec![user_line("intro")];
    lines.extend(run_lines);
    lines.push(user_line("outro"));
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Right);
    assert_eq!(focus(&app), Some(on_call(0, None)));
    app
}

/// A shell call answered by two lines, a write call answered by one line,
/// and a read call without a result.
fn run_of_three_calls() -> Vec<String> {
    vec![
        tool_calls(&[(
            "toolu_1",
            "Bash",
            serde_json::json!({"command": SHELL_COMMAND}),
        )]),
        tool_results(&[("toolu_1", SHELL_RESULT)]),
        tool_calls(&[(
            "toolu_2",
            "Write",
            serde_json::json!({"file_path": "notes.md", "content": WRITTEN_CONTENT}),
        )]),
        tool_results(&[("toolu_2", "File created successfully at: notes.md")]),
        tool_calls(&[(
            "toolu_3",
            "Read",
            serde_json::json!({"file_path": "src/lib.rs"}),
        )]),
    ]
}

fn app_on_run(dir: &tempfile::TempDir) -> App {
    app_on_first_call(dir, run_of_three_calls())
}

/// A shell call whose six-line command is truncated, then a short call
/// issued beside it, then both results: the second call's invocation shows
/// between the first call's parts.
fn interleaved_calls() -> Vec<String> {
    vec![
        tool_calls(&[
            (
                "toolu_1",
                "Bash",
                serde_json::json!({"command": "one\ntwo\nthree\nfour\nfive\nsix"}),
            ),
            ("toolu_2", "Bash", serde_json::json!({"command": "pwd"})),
        ]),
        tool_results(&[("toolu_1", "listing"), ("toolu_2", "/home")]),
    ]
}

fn view(app: &App) -> &ViewState {
    match app.app_mode() {
        AppMode::View(state) => state,
        AppMode::List => panic!("the viewer is closed"),
    }
}

fn focus(app: &App) -> Option<Focus> {
    view(app).focus
}

/// The call at `call` of the run, or its part `part`.
fn on_call(call: usize, part: Option<CallPart>) -> Focus {
    Focus {
        call_index: Some(call),
        call_part: part,
        ..Focus::message(RUN_MESSAGE)
    }
}

/// The content of each row of the focused part (`▌` mark).
fn marked_part_rows(app: &App) -> Vec<String> {
    let state = view(app);
    let (_, area) = state.focused_call_part().expect("a part is focused");
    state.rendered_lines[area.rows()]
        .iter()
        .map(|line| {
            let text = line.text();
            text.split_once(" │ ")
                .map_or(text.as_str(), |(_, content)| content)
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn status(app: &App) -> String {
    app.status_message
        .as_ref()
        .map(|(text, _)| text.clone())
        .unwrap_or_default()
}

/// The rows of the first call's invocation and of its result.
fn first_call_rows(app: &App) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    let call = &view(app).call_ranges[0];
    let result = call.result.as_ref().expect("the first call has a result");
    (call.input.rows(), result.rows())
}

#[test]
fn right_on_call_with_nothing_truncated_focuses_its_invocation() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);

    press(&mut app, KeyCode::Right);

    assert_eq!(focus(&app), Some(on_call(0, Some(CallPart::Invocation))));
    let marked = marked_part_rows(&app);
    assert!(
        marked[0].ends_with(SHELL_COMMAND),
        "the invocation's first row shows the command: {marked:?}"
    );
    assert!(
        !marked.iter().any(|row| row.contains("14 passed")),
        "the result's rows aren't marked: {marked:?}"
    );
}

#[test]
fn right_on_truncated_call_expands_it_then_focuses_its_invocation() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_first_call(&dir, interleaved_calls());
    let expanded_before = view(&app).expanded_tool_outputs.len();

    press(&mut app, KeyCode::Right);

    assert_eq!(
        view(&app).expanded_tool_outputs.len(),
        expanded_before + 1,
        "the call's input expands"
    );
    assert_eq!(
        focus(&app),
        Some(on_call(0, None)),
        "the call stays focused"
    );

    press(&mut app, KeyCode::Right);

    assert_eq!(focus(&app), Some(on_call(0, Some(CallPart::Invocation))));
}

#[test]
fn right_on_part_of_truncated_call_doesnt_move_focus_or_expand() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_first_call(&dir, interleaved_calls());
    let collapsed = view(&app).expanded_tool_outputs.clone();
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        view(&app).expanded_tool_outputs,
        collapsed,
        "`Enter` on the invocation truncates the call's input again"
    );

    for part in [CallPart::Invocation, CallPart::Result] {
        assert_eq!(focus(&app), Some(on_call(0, Some(part))));
        press(&mut app, KeyCode::Right);
        assert_eq!(
            focus(&app),
            Some(on_call(0, Some(part))),
            "`→` on the {part:?} keeps the focus on it"
        );
        assert_eq!(
            view(&app).expanded_tool_outputs,
            collapsed,
            "`→` on the {part:?} doesn't expand the truncated input"
        );
        press(&mut app, KeyCode::Char('J'));
    }
}

#[test]
fn left_on_either_part_focuses_its_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    press(&mut app, KeyCode::Right);

    press(&mut app, KeyCode::Left);
    let from_invocation = focus(&app);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Left);
    let from_result = focus(&app);

    assert_eq!(
        [from_invocation, from_result],
        [Some(on_call(0, None)), Some(on_call(0, None))],
        "`←` on the invocation and on the result focuses the whole call"
    );
    press(&mut app, KeyCode::Left);
    assert_eq!(
        focus(&app),
        Some(Focus::message(RUN_MESSAGE)),
        "the next `←` moves the focus from the call to the run's message"
    );
}

#[test]
fn j_and_k_step_between_parts_then_leave_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    press(&mut app, KeyCode::Right);

    let mut seen = Vec::new();
    for code in [
        KeyCode::Char('J'),
        KeyCode::Char('K'),
        KeyCode::Char('J'),
        KeyCode::Char('J'),
        KeyCode::Right,
        KeyCode::Char('K'),
        KeyCode::Char('J'),
        KeyCode::Char('K'),
    ] {
        press(&mut app, code);
        seen.push(focus(&app));
    }

    assert_eq!(
        seen,
        [
            Some(on_call(0, Some(CallPart::Result))),
            Some(on_call(0, Some(CallPart::Invocation))),
            Some(on_call(0, Some(CallPart::Result))),
            Some(on_call(1, None)),
            Some(on_call(1, Some(CallPart::Invocation))),
            Some(on_call(0, None)),
            Some(on_call(1, None)),
            Some(on_call(0, None)),
        ],
        "`J` from the result focuses the next call, and `K` from the invocation \
         focuses the stop `K` from the whole call focuses"
    );
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('K'));
    assert_eq!(
        focus(&app),
        Some(Focus::message(RUN_MESSAGE - 1)),
        "`K` from the run's first invocation focuses the message above"
    );
}

#[test]
fn j_from_invocation_of_call_without_result_leaves_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Right);
    assert_eq!(focus(&app), Some(on_call(2, Some(CallPart::Invocation))));

    press(&mut app, KeyCode::Char('J'));

    assert_eq!(focus(&app), Some(Focus::message(RUN_MESSAGE + 1)));
}

#[test]
fn y_copies_focused_part_and_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    app.set_clipboard_writer_for_test(record_copied_text);
    let copy = |app: &mut App| {
        let copied = copied_by(app, KeyCode::Char('y'));
        (status(app), copied.join(""))
    };

    let call = copy(&mut app);
    press(&mut app, KeyCode::Right);
    let invocation = copy(&mut app);
    press(&mut app, KeyCode::Char('J'));
    let result = copy(&mut app);
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Right);
    let written = copy(&mut app);

    assert_eq!(call.0, "Call copied to clipboard");
    assert_eq!(
        call.1,
        format!("Bash: {SHELL_COMMAND}\n\n{SHELL_RESULT}"),
        "the call copies its header, input and result"
    );
    assert_eq!(
        [invocation, result, written],
        [
            ("Invocation copied to clipboard", SHELL_COMMAND),
            ("Result copied to clipboard", SHELL_RESULT),
            ("Invocation copied to clipboard", WRITTEN_CONTENT.trim_end()),
        ]
        .map(|(status, text)| (status.to_owned(), text.to_owned()))
    );
}

#[test]
fn j_from_invocation_of_interleaved_call_focuses_its_own_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_first_call(&dir, interleaved_calls());
    let [first, second] = view(&app).call_ranges.as_slice() else {
        panic!("two calls expected");
    };
    assert!(
        first.input.end_line <= second.input.start_line
            && second.input.end_line <= first.result.as_ref().unwrap().start_line,
        "the second call's invocation shows between the first call's parts"
    );
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Right);

    press(&mut app, KeyCode::Char('J'));

    assert_eq!(focus(&app), Some(on_call(0, Some(CallPart::Result))));
    let marked = marked_part_rows(&app);
    assert!(
        marked.len() == 1 && marked[0].ends_with("listing"),
        "the first call's result alone is marked: {marked:?}"
    );
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(focus(&app), Some(on_call(1, None)));
}

#[test]
fn j_to_result_off_screen_scrolls_its_first_row_into_view() {
    const VIEWPORT: usize = 2;
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_first_call(&dir, interleaved_calls());
    app.handle_key(KeyCode::Right, KeyModifiers::empty(), VIEWPORT);
    finish_view_render(&mut app, VIEWPORT);
    app.handle_key(KeyCode::Right, KeyModifiers::empty(), VIEWPORT);
    let (invocation, result) = first_call_rows(&app);
    let offset = view(&app).scroll_offset;
    assert!(
        (offset..offset + VIEWPORT).contains(&invocation.start)
            && !(offset..offset + VIEWPORT).contains(&result.start),
        "the invocation shows and the result doesn't: offset {offset}, \
         invocation {invocation:?}, result {result:?}"
    );

    app.handle_key(KeyCode::Char('J'), KeyModifiers::empty(), VIEWPORT);

    assert_eq!(focus(&app), Some(on_call(0, Some(CallPart::Result))));
    let offset = view(&app).scroll_offset;
    assert!(
        (offset..offset + VIEWPORT).contains(&result.start),
        "the result's first row shows: offset {offset}, result {result:?}"
    );
}

#[test]
fn scrolling_keeps_part_on_screen_then_focuses_call_then_next_call() {
    const VIEWPORT: usize = 4;
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    press(&mut app, KeyCode::Right);
    let (invocation, result) = first_call_rows(&app);
    let second_call = view(&app).call_ranges[1].input.rows();
    let shows = |rows: &std::ops::Range<usize>, offset: usize| {
        offset < rows.end && rows.start < offset + VIEWPORT
    };
    assert!(
        shows(&invocation, view(&app).scroll_offset + 1)
            && result.start < invocation.end + VIEWPORT
            && second_call.start < result.end + VIEWPORT,
        "each step of the scroll shows one of the calls: invocation {invocation:?}, \
         result {result:?}, second call {second_call:?}"
    );

    let mut seen = Vec::new();
    while view(&app).scroll_offset < result.end {
        app.handle_key(KeyCode::Down, KeyModifiers::empty(), VIEWPORT);
        let offset = view(&app).scroll_offset;
        seen.push((offset, focus(&app)));
        assert!(
            seen.len() <= result.end,
            "the scroll reaches row {}",
            result.end
        );
    }

    let expected: Vec<_> = seen
        .iter()
        .map(|&(offset, _)| {
            let focus = if shows(&invocation, offset) {
                on_call(0, Some(CallPart::Invocation))
            } else if shows(&result, offset) {
                on_call(0, None)
            } else {
                on_call(1, None)
            };
            (offset, Some(focus))
        })
        .collect();
    assert_eq!(
        seen, expected,
        "the invocation stays focused while it shows, then its call while the result \
         shows, then the call on screen"
    );
}

#[test]
fn search_step_clears_part() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    search_view_for(&mut app, "passed");
    let stop = focus(&app).expect("the match is focused");
    press(&mut app, KeyCode::Right);
    assert_eq!(
        focus(&app).and_then(|focus| focus.call_part),
        Some(CallPart::Invocation)
    );

    press(&mut app, KeyCode::Char('n'));

    assert_eq!(
        focus(&app),
        Some(stop),
        "the next match focuses its call, not a part of it"
    );
}

#[test]
fn click_clears_part() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    press(&mut app, KeyCode::Right);
    let frame = Rect::new(0, 0, 80, 20);
    let layout = crate::tui::ui::view_layout_rects(frame, &app, view(&app));
    let (invocation, _) = first_call_rows(&app);
    let screen_row = layout.content.y + (invocation.start - view(&app).scroll_offset) as u16;

    assert!(app.handle_view_click(screen_row, frame));

    assert_eq!(focus(&app), Some(Focus::message(RUN_MESSAGE)));
}

#[test]
fn focused_part_stays_focused_while_rows_render_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('J'));
    let rows_before = view(&app).rendered_lines.len();

    app.check_view_resize(30);
    finish_view_render(&mut app, 17);

    assert_ne!(
        view(&app).rendered_lines.len(),
        rows_before,
        "the narrower frame wraps rows"
    );
    assert_eq!(focus(&app), Some(on_call(0, Some(CallPart::Result))));
    let marked = marked_part_rows(&app);
    assert!(
        marked.concat().contains("14 passed"),
        "the result's rows are marked: {marked:?}"
    );
}

#[test]
fn result_copy_during_refresh_copies_focused_result_once_new_rows_show() {
    let home = ClaudeHome::new();
    let path = home.transcript("session");
    let mut lines = vec![user_line("intro")];
    lines.extend(tool_run_lines());
    lines.push(user_line("outro"));
    write_lines(&path, lines.clone());
    let mut app = viewer_on(&home);
    app.set_clipboard_writer_for_test(record_copied_text);
    for code in [
        KeyCode::Char('J'),
        KeyCode::Right,
        KeyCode::Char('J'),
        KeyCode::Right,
        KeyCode::Char('J'),
    ] {
        press(&mut app, code);
    }
    let read_result = Some(on_call(1, Some(CallPart::Result)));
    assert_eq!(focus(&app), read_result);
    lines.push(user_line("new message"));
    write_lines(&path, lines);

    let copied_before_refresh = copied_during(&mut app, |app| {
        app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, 17);
        app.handle_key(KeyCode::Char('y'), KeyModifiers::empty(), 17);
    });
    let copied = copied_during(&mut app, |app| {
        serve_session_refresh(app);
        assert!(finish_pending_view_reload(app, 17));
    });

    assert!(
        copied_before_refresh.is_empty(),
        "the copy waits for the refresh: {copied_before_refresh:?}"
    );
    assert!(
        view(&app)
            .rendered_lines
            .iter()
            .any(|line| line.text().contains("new message")),
        "the refresh shows the new message"
    );
    assert_eq!(focus(&app), read_result);
    assert_eq!(copied, ["short"]);
    assert_eq!(status(&app), "Result copied to clipboard");
}

#[test]
fn focused_part_whose_call_a_render_no_longer_shows_falls_back_to_message() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_on_run(&dir);
    app.set_clipboard_writer_for_test(record_copied_text);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('J'));

    // In truncated mode, calls aren't stops.
    press(&mut app, KeyCode::Char('t'));

    assert_eq!(view(&app).tool_display, ToolDisplayMode::Truncated);
    assert_eq!(focus(&app), Some(Focus::message(RUN_MESSAGE)));
    copied_by(&mut app, KeyCode::Char('y'));
    assert_eq!(status(&app), "Message copied to clipboard");
}
