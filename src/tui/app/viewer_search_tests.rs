//! The viewer's search on its own thread: keys typed during a search show
//! at once, a superseded search stops, a paste runs one search, and a
//! render of new rows keeps the stops without searching again.

use super::interaction_tests::{
    app_with_tool_conversation, press, view_state, write_named_conversation,
};
use super::test_waits::{VIEWER_READ_LANDS, finish_view_render, finish_view_search};
use super::view_state::VIEW_SEARCH_PAUSE;
use super::viewer_search::{ViewerSearchWorker, find_stops};
use super::*;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::sync::{Mutex, mpsc};

/// Two lines containing `cache rebuild`.
const TWO_STOPS: &str = "cache rebuild first\n\ncache rebuild again";

/// One line containing `cache rebuild`, below the first screen.
fn stop_below_first_screen() -> String {
    format!("{}\n\ncache rebuild", "word ".repeat(400))
}

/// The queries a worker searched, in order, each with whether its search
/// finished.
type Searched = Arc<Mutex<Vec<(String, bool)>>>;

fn searched(searched: &Searched) -> Vec<(String, bool)> {
    searched.lock().unwrap().clone()
}

fn finished(query: &str) -> (String, bool) {
    (query.to_owned(), true)
}

fn stopped(query: &str) -> (String, bool) {
    (query.to_owned(), false)
}

/// The viewer of one message, `text`, searching through `worker`.
fn viewer_of(text: &str, worker: ViewerSearchWorker) -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    write_named_conversation(&path, text);
    let mut app = app_with_tool_conversation(path, ToolDisplayMode::Hidden);
    app.viewer_search = Some(worker);
    (dir, app)
}

/// A worker running the viewer's search, recording each search.
fn recording_worker() -> (ViewerSearchWorker, Searched) {
    let searched = Searched::default();
    let record = Arc::clone(&searched);
    let worker = ViewerSearchWorker::spawn_with(Box::new(move |texts, query, keep_going| {
        let found = find_stops(texts, query, keep_going);
        record
            .lock()
            .unwrap()
            .push((query.to_owned(), found.is_some()));
        found
    }));
    (worker, searched)
}

/// The gate a [`gated_worker`] stops each search at, before its first text.
pub(super) struct Gate {
    started: mpsc::Receiver<String>,
    release: mpsc::Sender<()>,
    returned: mpsc::Receiver<(String, bool)>,
}

impl Gate {
    /// The query of the next search to reach the gate.
    pub(super) fn next_search(&self) -> String {
        self.started
            .recv_timeout(VIEWER_READ_LANDS)
            .expect("a search reaches the gate")
    }

    pub(super) fn let_one_through(&self) {
        self.release.send(()).unwrap();
    }

    /// The query of the next search to return, and whether it finished.
    pub(super) fn next_return(&self) -> (String, bool) {
        self.returned
            .recv_timeout(VIEWER_READ_LANDS)
            .expect("a search returns")
    }
}

/// A worker that stops each search at the returned gate. With
/// `honours_stop` false, a superseded search searches to its end and sends
/// its stops anyway.
pub(super) fn gated_worker(honours_stop: bool) -> (ViewerSearchWorker, Gate) {
    let (started_tx, started) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let (returned_tx, returned) = mpsc::channel();
    let worker = ViewerSearchWorker::spawn_with(Box::new(move |texts, query, keep_going| {
        let _ = started_tx.send(query.to_owned());
        let _ = released.recv();
        let found = if honours_stop {
            find_stops(texts, query, keep_going)
        } else {
            find_stops(texts, query, &|| true)
        };
        let _ = returned_tx.send((query.to_owned(), found.is_some()));
        found
    }));
    let gate = Gate {
        started,
        release,
        returned,
    };
    (worker, gate)
}

fn type_into(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c));
    }
}

fn press_ctrl(app: &mut App, c: char) {
    app.handle_key(KeyCode::Char(c), KeyModifiers::CONTROL, 17);
}

/// The pause after typing passes, and the event loop sends the search.
fn pass_typing_pause(app: &mut App) {
    app.clock().sleep(VIEW_SEARCH_PAUSE);
    app.send_due_view_search();
}

fn is_paused(app: &App) -> bool {
    matches!(
        view_state(app).pending_search,
        Some(PendingViewSearch::Paused { .. })
    )
}

fn is_running(app: &App) -> bool {
    matches!(
        view_state(app).pending_search,
        Some(PendingViewSearch::Running { .. })
    )
}

/// The rows of the frame the app draws, wide enough for the search's whole
/// status bar, without trailing spaces.
pub(super) fn frame_rows(app: &App) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
    terminal
        .draw(|frame| crate::tui::ui::render(frame, app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// The search line in the frame the app draws: the row starting with the
/// query's label.
fn search_line(app: &App) -> String {
    frame_rows(app)
        .into_iter()
        .find(|row| row.starts_with("  words:") || row.starts_with("  exact:"))
        .expect("the frame shows the search line")
}

/// The status bar in the frame the app draws: its last row.
pub(super) fn status_bar(app: &App) -> String {
    frame_rows(app).pop().expect("the frame has rows")
}

/// Let the stopped search return, and check that it stopped at its first
/// check; its stops, if any arrived, aren't shown.
fn assert_search_stopped(app: &mut App, gate: &Gate) {
    gate.let_one_through();
    assert_eq!(
        gate.next_return(),
        stopped("cache"),
        "the running search stops at its first check"
    );
    app.receive_view_search_results(17, Duration::ZERO);
}

#[test]
fn keys_typed_during_search_show_at_once_and_stop_that_search() {
    let (worker, gate) = gated_worker(true);
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    pass_typing_pause(&mut app);
    assert_eq!(gate.next_search(), "cache");

    type_into(&mut app, " rebuild");

    assert_eq!(
        view_state(&app).search_query,
        "cache rebuild",
        "the keys typed while the search runs edit the query"
    );
    assert!(
        search_line(&app).starts_with("  words: cache rebuild "),
        "the search line shows the edited query: {:?}",
        search_line(&app)
    );
    gate.let_one_through();
    assert_eq!(
        gate.next_return(),
        stopped("cache"),
        "the edit stops the running search at its first check"
    );
    pass_typing_pause(&mut app);
    assert_eq!(gate.next_search(), "cache rebuild");
    gate.let_one_through();
    finish_view_search(&mut app);
    assert_eq!(gate.next_return(), finished("cache rebuild"));
    assert_eq!(view_state(&app).search_stops.stops.len(), 2);
}

#[test]
fn paste_runs_single_search_once_typing_pauses() {
    let (worker, searches) = recording_worker();
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    let just_short_of_pause = VIEW_SEARCH_PAUSE - Duration::from_millis(1);

    type_into(&mut app, "cache");
    app.clock().sleep(just_short_of_pause);
    type_into(&mut app, " rebuild");
    app.clock().sleep(just_short_of_pause);
    app.send_due_view_search();

    assert!(
        is_paused(&app),
        "each key restarts the pause, so the search is still paused"
    );
    finish_view_search(&mut app);
    assert_eq!(searched(&searches), [finished("cache rebuild")]);
    assert_eq!(view_state(&app).search_stops.stops.len(), 2);
}

#[test]
fn clearing_query_clears_stops_without_search() {
    for clear in ['u', 'w'] {
        let (worker, searches) = recording_worker();
        let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
        press(&mut app, KeyCode::Char('/'));
        type_into(&mut app, "cache");
        finish_view_search(&mut app);

        press_ctrl(&mut app, clear);

        let state = view_state(&app);
        assert!(
            state.search_stops.stops.is_empty(),
            "Ctrl+{clear} clears the stops"
        );
        assert_eq!(
            state.pending_search, None,
            "Ctrl+{clear} doesn't schedule a search"
        );
        assert_eq!(
            searched(&searches),
            [finished("cache")],
            "Ctrl+{clear} doesn't send a search"
        );
    }
}

#[test]
fn enter_during_typing_pause_searches_at_once_and_stays_on_stops() {
    let (worker, _searches) = recording_worker();
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");

    press(&mut app, KeyCode::Enter);

    assert!(is_running(&app), "the search is sent without the pause");
    assert_eq!(view_state(&app).search_mode, ViewSearchMode::Active);
    finish_view_search(&mut app);
    let state = view_state(&app);
    assert_eq!(state.search_mode, ViewSearchMode::Active);
    assert_eq!(state.search_stops.stops.len(), 2);
}

#[test]
fn enter_keeps_search_without_stop_open_at_zero_of_zero() {
    let (worker, _searches) = recording_worker();
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "zzqqxj");
    press(&mut app, KeyCode::Enter);

    finish_view_search(&mut app);

    assert_eq!(view_state(&app).search_mode, ViewSearchMode::Active);
    assert!(
        status_bar(&app).contains("/ words: zzqqxj  0/0  next  Nprev"),
        "{:?}",
        status_bar(&app)
    );
}

#[test]
fn status_bar_shows_searching_after_enter_while_search_runs() {
    let (worker, gate) = gated_worker(true);
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    press(&mut app, KeyCode::Enter);
    assert_eq!(gate.next_search(), "cache");

    app.clock().sleep(Duration::from_millis(100));

    assert!(
        status_bar(&app).contains("/ words: cache  ⠙ searching  next  Nprev"),
        "the status bar shows the running search in place of the count: {:?}",
        status_bar(&app)
    );
    gate.let_one_through();
}

#[test]
fn next_stop_key_before_stops_arrive_doesnt_move() {
    let (worker, gate) = gated_worker(true);
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    press(&mut app, KeyCode::Enter);
    assert_eq!(gate.next_search(), "cache");

    press(&mut app, KeyCode::Char('n'));
    gate.let_one_through();
    finish_view_search(&mut app);

    let state = view_state(&app);
    assert_eq!(state.search_stops.stops.len(), 2);
    assert_eq!(
        state.search_stops.position,
        StopPosition::On(0),
        "`n` pressed before the stops arrived isn't kept for them"
    );
}

#[test]
fn position_before_stop_steps_to_neighbouring_stops_and_wraps() {
    let stop_in_entry = |entry_index| ViewStop {
        place: crate::tui::viewer::StopPlace::first_of(entry_index),
        kind: crate::tui::viewer::StopBlockKind::Text,
        line: 0..1,
        rank: 0,
    };
    let stops_before = |index| ViewStops {
        rule: None,
        stops: vec![stop_in_entry(1), stop_in_entry(4), stop_in_entry(7)],
        position: StopPosition::Before(index),
        first_index: 0,
    };

    let steps: Vec<_> = [0, 1, 3]
        .map(|index| {
            let stops = stops_before(index);
            (stops.next_index(), stops.previous_index())
        })
        .into();

    assert_eq!(
        steps,
        [(Some(0), Some(2)), (Some(1), Some(0)), (Some(0), Some(2))],
        "from before stop i, `n` goes to stop i and `N` to stop i - 1; before the \
         first stop `N` wraps to the last, and after the last `n` wraps to the first"
    );
    assert!(
        stops_before(2).current_stop().is_none(),
        "a position before a stop isn't on any stop"
    );
}

#[test]
fn view_moved_while_search_runs_stays_where_it_was_moved() {
    let (worker, gate) = gated_worker(true);
    let (_dir, mut app) = viewer_of(&stop_below_first_screen(), worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache rebuild");
    press(&mut app, KeyCode::Enter);
    assert_eq!(gate.next_search(), "cache rebuild");

    for _ in 0..3 {
        press(&mut app, KeyCode::Down);
    }
    let moved_to = view_state(&app).scroll_offset;
    gate.let_one_through();
    finish_view_search(&mut app);

    let state = view_state(&app);
    assert_eq!(state.search_stops.stops.len(), 1);
    assert_eq!(
        (moved_to, state.scroll_offset),
        (3, 3),
        "the view stays where the user scrolled while the search ran"
    );
}

#[test]
fn older_search_stops_arent_shown_and_newest_go_to_first_stop() {
    let (worker, gate) = gated_worker(false);
    let (_dir, mut app) = viewer_of(&stop_below_first_screen(), worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    pass_typing_pause(&mut app);
    assert_eq!(gate.next_search(), "cache");
    type_into(&mut app, " rebuild");
    pass_typing_pause(&mut app);
    assert!(
        gate.started.try_recv().is_err(),
        "the newer search starts only once the running search returns"
    );

    gate.let_one_through();
    assert_eq!(gate.next_return(), finished("cache"));
    assert_eq!(gate.next_search(), "cache rebuild");
    app.receive_view_search_results(17, VIEWER_READ_LANDS);

    let state = view_state(&app);
    assert!(
        state.search_stops.stops.is_empty() && state.scroll_offset == 0,
        "the older search's stops aren't shown"
    );
    assert!(is_running(&app), "the newest search still runs");
    gate.let_one_through();
    finish_view_search(&mut app);
    let state = view_state(&app);
    assert_eq!(state.search_stops.stops.len(), 1);
    let rows = state.current_stop_rows.clone().unwrap();
    assert!(
        state.scroll_offset > 0
            && (state.scroll_offset..state.scroll_offset + 17).contains(&rows.start),
        "the view goes to the stop below the first screen: {rows:?} from {}",
        state.scroll_offset
    );
}

#[test]
fn render_of_new_rows_keeps_stops_and_current_stop_without_searching_again() {
    let (worker, searches) = recording_worker();
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    press(&mut app, KeyCode::Enter);
    finish_view_search(&mut app);
    press(&mut app, KeyCode::Char('n'));
    let stops = view_state(&app).search_stops.clone();

    for (key, frame_width) in [(None, 60), (Some('t'), 60), (Some('T'), 60), (None, 90)] {
        if let Some(key) = key {
            press(&mut app, KeyCode::Char(key));
        }
        app.check_view_resize(frame_width);
        finish_view_render(&mut app, 17);
        let state = view_state(&app);
        assert!(
            !is_running(&app),
            "{key:?} at {frame_width} doesn't send a search"
        );
        assert_eq!(
            state.search_stops, stops,
            "the stops and the current stop stay"
        );
        assert_eq!(
            current_stop_text(&app),
            "cache rebuild again",
            "the current stop's rows are found again"
        );
    }
    assert_eq!(searched(&searches), [finished("cache")]);
}

#[test]
fn render_of_new_rows_finds_current_stop_again_without_scrolling_to_it() {
    let (worker, _searches) = recording_worker();
    let (_dir, mut app) = viewer_of(&stop_below_first_screen(), worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache rebuild");
    press(&mut app, KeyCode::Enter);
    finish_view_search(&mut app);
    assert!(
        view_state(&app).scroll_offset > 0,
        "the view goes to the stop"
    );
    press(&mut app, KeyCode::Home);

    app.check_view_resize(90);
    finish_view_render(&mut app, 17);

    assert_eq!(
        view_state(&app).scroll_offset,
        0,
        "the view doesn't scroll when the current stop is found again"
    );
    assert_eq!(current_stop_text(&app), "cache rebuild");
}

/// The text of the rows of the current stop's line, the ledger columns
/// left out.
fn current_stop_text(app: &App) -> String {
    let state = view_state(app);
    let rows = state
        .current_stop_rows
        .clone()
        .expect("the current stop's rows are found");
    let column = crate::tui::viewer::row_content_column(state.show_timing);
    state.rendered_lines[rows]
        .iter()
        .map(|line| line.text().chars().skip(column).collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

/// The key forms that add or remove the `"` in front of a query.
pub(super) const EXACT_TOGGLES: [(KeyCode, KeyModifiers); 3] = [
    (KeyCode::BackTab, KeyModifiers::SHIFT),
    (KeyCode::Char('/'), KeyModifiers::CONTROL),
    (KeyCode::Char('7'), KeyModifiers::CONTROL),
];

#[test]
fn each_exact_toggle_form_adds_and_removes_quote_in_search_line() {
    for (code, modifiers) in EXACT_TOGGLES {
        let (worker, _searches) = recording_worker();
        let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
        press(&mut app, KeyCode::Char('/'));
        type_into(&mut app, "cache");

        app.handle_key(code, modifiers, 17);
        assert_eq!(
            view_state(&app).search_query,
            "\"cache",
            "{code:?} with {modifiers:?} adds the quote"
        );
        assert!(
            search_line(&app).starts_with("  exact: \"cache"),
            "{:?}",
            search_line(&app)
        );

        app.handle_key(code, modifiers, 17);
        assert_eq!(
            view_state(&app).search_query,
            "cache",
            "{code:?} with {modifiers:?} removes the quote"
        );
    }
}

#[test]
fn each_exact_toggle_form_searches_open_search_again_at_once() {
    for (code, modifiers) in EXACT_TOGGLES {
        let (worker, searches) = recording_worker();
        let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
        press(&mut app, KeyCode::Char('/'));
        type_into(&mut app, "cache");
        press(&mut app, KeyCode::Enter);
        finish_view_search(&mut app);

        app.handle_key(code, modifiers, 17);

        assert!(
            is_running(&app),
            "{code:?} with {modifiers:?} searches without the pause"
        );
        finish_view_search(&mut app);
        assert_eq!(
            searched(&searches),
            [finished("cache"), finished("\"cache")]
        );
        assert_eq!(view_state(&app).search_mode, ViewSearchMode::Active);
    }
}

#[test]
fn opening_search_line_during_search_keeps_query_and_search() {
    let (worker, gate) = gated_worker(true);
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    press(&mut app, KeyCode::Enter);
    assert_eq!(gate.next_search(), "cache");

    press(&mut app, KeyCode::Char('/'));

    assert!(
        search_line(&app).starts_with("  words: cache "),
        "the search line shows the query for editing: {:?}",
        search_line(&app)
    );
    assert!(is_running(&app), "the search keeps running");
    gate.let_one_through();
    finish_view_search(&mut app);
    assert_eq!(view_state(&app).search_stops.stops.len(), 2);
}

#[test]
fn search_line_shows_label_and_query_and_bar_shows_searching_past_spinner_delay() {
    let (worker, gate) = gated_worker(true);
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    assert!(
        search_line(&app).starts_with("  words: cache ")
            && search_line(&app).ends_with("start with \" for exact"),
        "the search line shows the label, the query and the hint: {:?}",
        search_line(&app)
    );
    pass_typing_pause(&mut app);
    assert_eq!(gate.next_search(), "cache");
    assert!(!status_bar(&app).contains("searching"));

    app.clock().sleep(Duration::from_millis(100));
    assert!(
        status_bar(&app).contains("⠙ searching  next"),
        "{:?}",
        status_bar(&app)
    );
    app.clock().sleep(Duration::from_secs(1));
    assert!(
        status_bar(&app).contains("⠸ searching 1s  next"),
        "{:?}",
        status_bar(&app)
    );

    gate.let_one_through();
    finish_view_search(&mut app);
    assert!(
        status_bar(&app).contains("│  1/2  next  Nprev  Shift+Tab exact  Esc clear"),
        "the bar under the search line shows the count and the keys: {:?}",
        status_bar(&app)
    );
}

#[test]
fn closing_search_during_search_stops_it() {
    for after_enter in [false, true] {
        let (worker, gate) = gated_worker(true);
        let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
        press(&mut app, KeyCode::Char('/'));
        type_into(&mut app, "cache");
        if after_enter {
            press(&mut app, KeyCode::Enter);
        } else {
            pass_typing_pause(&mut app);
        }
        assert_eq!(gate.next_search(), "cache");

        press(&mut app, KeyCode::Esc);

        assert_search_stopped(&mut app, &gate);
        let state = view_state(&app);
        assert_eq!(
            (&state.search_mode, state.search_stops.stops.len()),
            (&ViewSearchMode::Off, 0),
            "the search is off without stops (after Enter: {after_enter})"
        );
        assert_eq!(state.pending_search, None);
    }
}

#[test]
fn leaving_view_during_search_stops_it() {
    let (worker, gate) = gated_worker(true);
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    press(&mut app, KeyCode::Enter);
    assert_eq!(gate.next_search(), "cache");

    press(&mut app, KeyCode::Char('q'));

    assert!(matches!(app.app_mode(), AppMode::List));
    assert_search_stopped(&mut app, &gate);
}

#[test]
fn dropping_app_during_search_stops_it() {
    let (worker, gate) = gated_worker(true);
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    press(&mut app, KeyCode::Enter);
    assert_eq!(gate.next_search(), "cache");

    drop(app);

    gate.let_one_through();
    assert_eq!(
        gate.next_return(),
        stopped("cache"),
        "the running search stops at its first check"
    );
}

#[test]
#[should_panic(expected = "the search panicked")]
fn search_thread_panic_resumes_where_stops_are_received() {
    let worker = ViewerSearchWorker::spawn_with(Box::new(|_, _, _| panic!("the search panicked")));
    let (_dir, mut app) = viewer_of(TWO_STOPS, worker);
    press(&mut app, KeyCode::Char('/'));
    type_into(&mut app, "cache");
    press(&mut app, KeyCode::Enter);

    finish_view_search(&mut app);
}
