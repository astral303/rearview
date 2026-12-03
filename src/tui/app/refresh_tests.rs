use super::claude_home::{
    ClaudeHome, admitted_cache, another_rearview, app_reading, serve_list_refresh,
};
use super::refresh_state::AppliedChanges;
use super::search_texts_tests::receive_until;
use super::*;
use crate::cache_file::test_support::TemporaryCacheDirectory;
use crate::clock::TestClock;
use crate::error::AppError;
use crate::history::environment::test_support::test_environment;
use crate::history::fingerprint::CachedFingerprint;
use crate::history::provider::SessionTitle;
use crate::history::sqlite_cache::refresh::RefreshOwnership;
use crate::history::sqlite_cache::refresh::tests::{
    allow_owner_commits, fail_acquisitions, fail_owner_commits,
};
use crate::history::{
    AwaitedRefresh, FoundSession, NextStep, OtherRearview, ProcessIdentity, RefreshOutcome,
    SessionChanges, Source, UpdatedSession,
};
use crate::search::test_fixtures::one_message_conversation;
use chrono::TimeZone;
use std::path::Path;

fn fingerprint(size: u64) -> CachedFingerprint {
    CachedFingerprint {
        file_size: size,
        mtime_secs: size,
        mtime_nsecs: 0,
    }
}

/// A session named `name`, active at `minute` past noon, read from
/// transcripts of `size` bytes.
pub(super) fn session(name: &str, text: &str, minute: u32, size: u64) -> Conversation {
    let mut row = one_message_conversation(
        text,
        chrono::Local
            .with_ymd_and_hms(2026, 10, 1, 12, minute, 0)
            .unwrap(),
        None,
        None,
        Some("project"),
    );
    row.path = PathBuf::from(format!("/sessions/{name}.jsonl"));
    row.session_id = name.to_owned();
    row.fingerprint = Some(fingerprint(size));
    row
}

/// An app listing `rows`, newest first, without any agent's storage.
pub(super) fn app_listing(rows: Vec<Conversation>) -> App {
    app_reading(rows, test_environment(Vec::new(), None))
}

pub(super) fn listed_names(app: &App) -> Vec<&str> {
    app.filtered()
        .iter()
        .map(|&index| app.conversations()[index].session_id.as_str())
        .collect()
}

pub(super) fn selected_name(app: &App) -> Option<&str> {
    app.selected()
        .and_then(|row| app.filtered().get(row))
        .map(|&index| app.conversations()[index].session_id.as_str())
}

/// The sender of `app`'s search results, in place of its search worker's.
pub(super) fn take_over_search_results(app: &mut App) -> std::sync::mpsc::Sender<SearchResponse> {
    let (results, search_rx) = std::sync::mpsc::channel();
    app.search_rx = search_rx;
    results
}

/// Answer `app`'s current search with the rows at `filtered`, through
/// `results` from [`take_over_search_results`].
pub(super) fn answer_search(
    app: &mut App,
    results: &std::sync::mpsc::Sender<SearchResponse>,
    filtered: Vec<usize>,
) {
    results
        .send(SearchResponse {
            filtered,
            generation: app.search_generation(),
            mode: ListSearchMode::Lexical,
            evidence: std::collections::HashMap::new(),
            lines: ResultLines::default(),
            is_exact_literal: false,
        })
        .unwrap();
    assert!(app.receive_search_results(), "the app applies the results");
}

fn new_session(row: Conversation) -> UpdatedSession {
    UpdatedSession {
        row,
        replaces_listed_row: false,
        next: NextStep::Settled,
    }
}

fn changed_session(row: Conversation) -> UpdatedSession {
    UpdatedSession {
        row,
        replaces_listed_row: true,
        next: NextStep::Settled,
    }
}

pub(super) fn status_text(app: &App) -> Option<&str> {
    app.status_message().map(|(message, _)| message.as_str())
}

/// The outcome of a `Ctrl+R` refresh that found `changes`.
pub(super) fn refresh_found(
    changes: SessionChanges,
) -> std::result::Result<RefreshOutcome, RefreshFailure> {
    Ok(RefreshOutcome::Changes(Box::new(changes)))
}

#[test]
fn new_session_is_listed_by_its_time() {
    let mut app = app_listing(vec![session("b", "b", 10, 1), session("a", "a", 5, 1)]);
    app.begin_refresh().unwrap();

    app.finish_refresh(refresh_found(SessionChanges {
        updated: vec![
            new_session(session("c", "c", 20, 1)),
            new_session(session("between", "x", 7, 1)),
        ],
        ..Default::default()
    }));

    assert_eq!(listed_names(&app), ["c", "b", "between", "a"]);
    assert_eq!(status_text(&app), Some("2 new"));
    assert!(!app.is_refreshing());
}

#[test]
fn changed_session_replaces_its_row() {
    let mut app = app_listing(vec![
        session("b", "b", 10, 1),
        session("a", "first words", 5, 1),
    ]);

    let applied = app.apply_session_changes(SessionChanges {
        updated: vec![changed_session(session("a", "second words", 20, 2))],
        ..Default::default()
    });

    assert_eq!(applied.changed, 1);
    assert_eq!(listed_names(&app), ["a", "b"]);
    assert_eq!(app.conversations().len(), 2);
    assert_eq!(app.conversations()[0].preview, "second words");
    assert_eq!(app.conversations()[0].fingerprint, Some(fingerprint(2)));
}

#[test]
fn session_gone_from_disk_is_removed() {
    let gone = session("a", "a", 5, 1);
    let mut app = app_listing(vec![session("b", "b", 10, 1), gone.clone()]);

    let applied = app.apply_session_changes(SessionChanges {
        removed: vec![gone.path],
        ..Default::default()
    });

    assert_eq!(applied.removed, 1);
    assert_eq!(listed_names(&app), ["b"]);
}

#[test]
fn selection_stays_on_its_session() {
    let mut app = app_listing(vec![session("b", "b", 10, 1), session("a", "a", 5, 1)]);
    app.handle_key(KeyCode::Down, KeyModifiers::NONE, 10);
    assert_eq!(selected_name(&app), Some("a"));

    app.apply_session_changes(SessionChanges {
        updated: vec![new_session(session("c", "c", 20, 1))],
        ..Default::default()
    });

    assert_eq!(selected_name(&app), Some("a"));
}

#[test]
fn selection_moves_to_first_row_when_its_session_is_removed() {
    let selected = session("b", "b", 10, 1);
    let mut app = app_listing(vec![session("c", "c", 20, 1), selected.clone()]);
    app.handle_key(KeyCode::Down, KeyModifiers::NONE, 10);
    assert_eq!(selected_name(&app), Some("b"));

    app.apply_session_changes(SessionChanges {
        removed: vec![selected.path],
        ..Default::default()
    });

    assert_eq!(selected_name(&app), Some("c"));
}

#[test]
fn wheel_turn_while_search_doesnt_show_any_rows_stops_keeping_selection_after_refresh() {
    let mut app = app_listing(vec![session("c", "c", 20, 1), session("b", "b", 10, 1)]);
    app.handle_key(KeyCode::Down, KeyModifiers::NONE, 10);
    app.apply_session_changes(SessionChanges {
        updated: vec![new_session(session("d", "d", 30, 1))],
        ..Default::default()
    });
    assert_eq!(selected_name(&app), Some("b"));
    // A stand-in for the search worker answers without any rows, then with
    // every row.
    let results = take_over_search_results(&mut app);
    answer_search(&mut app, &results, Vec::new());
    assert_eq!(selected_name(&app), None);

    app.scroll_mouse(1, 10);
    answer_search(&mut app, &results, vec![0, 1, 2]);

    assert_eq!(listed_names(&app), ["d", "c", "b"]);
    assert_eq!(
        selected_name(&app),
        Some("d"),
        "after the wheel turn, the results select their first row"
    );
}

#[test]
fn refresh_reruns_query() {
    let mut app = app_listing(vec![
        session("b", "unrelated", 10, 1),
        session("a", "needle", 5, 1),
    ]);
    app.set_query_for_test("needle");
    app.update_filter_for_test();
    app.settle_search_for_test();
    assert_eq!(listed_names(&app), ["a"]);

    app.apply_session_changes(SessionChanges {
        updated: vec![
            new_session(session("c", "another needle", 20, 1)),
            new_session(session("d", "nothing here", 30, 1)),
        ],
        ..Default::default()
    });
    app.settle_search_for_test();

    assert_eq!(listed_names(&app), ["c", "a"]);
}

#[test]
fn search_finds_changed_session_by_its_new_text() {
    let mut app = app_listing(vec![
        session("b", "b", 10, 1),
        session("a", "original wording", 5, 1),
    ]);
    app.apply_session_changes(SessionChanges {
        updated: vec![changed_session(session("a", "revised wording", 5, 2))],
        ..Default::default()
    });

    app.set_query_for_test("revised");
    app.update_filter_for_test();
    app.settle_search_for_test();
    assert_eq!(listed_names(&app), ["a"]);

    app.set_query_for_test("original");
    app.update_filter_for_test();
    app.settle_search_for_test();
    assert!(listed_names(&app).is_empty());
}

#[test]
fn second_refresh_doesnt_begin_while_one_runs() {
    let mut app = app_listing(vec![session("a", "a", 5, 1)]);

    assert!(app.begin_refresh().is_some());
    assert!(app.begin_refresh().is_none());

    app.finish_refresh(refresh_found(SessionChanges::default()));
    assert!(app.begin_refresh().is_some());
}

/// A list `Ctrl+R` pressed while another job runs waits, one at most, and
/// begins once that job's outcome is applied.
#[test]
fn ctrl_r_pressed_twice_while_refresh_runs_requests_one_list_refresh() {
    let mut app = app_listing(vec![session("a", "a", 5, 1)]);
    app.begin_refresh().unwrap();

    app.request_list_refresh();
    app.request_list_refresh();

    assert!(app.begin_requested_refresh().is_none());
    app.finish_refresh(refresh_found(SessionChanges::default()));
    assert!(app.begin_requested_refresh().is_some());
    app.finish_refresh(refresh_found(SessionChanges::default()));
    assert!(
        app.begin_requested_refresh().is_none(),
        "the second press doesn't request a second refresh"
    );
}

#[test]
fn refresh_doesnt_begin_while_list_loads() {
    let mut app = App::new_loading_with_options(
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        ListScope::default(),
        TuiSearchOptions::default(),
        test_environment(Vec::new(), None),
    );

    assert!(app.begin_refresh().is_none());
    assert!(!app.is_refreshing());
}

#[test]
fn known_sessions_are_listed_rows_and_skipped_sessions() {
    let mut app = app_listing(vec![session("a", "a", 5, 7)]);
    let found = |size| FoundSession {
        source: Source::Claude,
        fingerprint: Some(fingerprint(size)),
        has_transient_read_error: false,
    };
    let skipped = SkippedSessions {
        unlisted: HashMap::from([(PathBuf::from("/sessions/empty.jsonl"), found(3))]),
        unreadable: HashMap::from([(PathBuf::from("/sessions/broken.jsonl"), found(4))]),
    };
    app.add_skipped_sessions(skipped.clone());

    let known = app.begin_refresh().unwrap();

    assert_eq!(
        known.listed,
        HashMap::from([(PathBuf::from("/sessions/a.jsonl"), found(7))])
    );
    assert_eq!(known.skipped, skipped);
}

/// Hand `app` the outcome of a delete of the session at `path`.
pub(super) fn finish_deleting(app: &mut App, path: &Path) {
    app.finish_list_change(crate::tui::list_change::ListChangeOutcome::Deleted {
        path: path.to_path_buf(),
        title: app.listed_title(path),
        result: Ok(crate::history::provider::Deleted::just_the_session()),
        stages: crate::tui::list_change::DeleteStages::default(),
    });
}

#[test]
fn session_deleted_during_refresh_stays_deleted() {
    let doomed = session("a", "a", 5, 1);
    let mut app = app_listing(vec![session("b", "b", 10, 1), doomed.clone()]);
    app.begin_refresh().unwrap();
    app.handle_key(KeyCode::Down, KeyModifiers::NONE, 10);
    finish_deleting(&mut app, &doomed.path);

    app.finish_refresh(refresh_found(SessionChanges {
        updated: vec![changed_session(session("a", "grew", 15, 2))],
        removed: vec![doomed.path],
        ..Default::default()
    }));

    assert_eq!(listed_names(&app), ["b"]);
    assert_eq!(status_text(&app), None, "nothing the refresh found applied");
}

#[test]
fn renamed_session_keeps_lists_last_message_preview() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["first", "last"]);
    let mut app = home.app();
    app.set_show_last(true);

    app.show_renamed_session(
        0,
        "Renamed",
        &crate::history::provider::RenamedTitle::InTranscript,
    );
    serve_session_refresh(&mut app);

    assert_shows_the_last_message_preview(&app.conversations()[0]);
}

/// `row`, read from a session of two messages, previews them last message
/// first.
fn assert_shows_the_last_message_preview(row: &Conversation) {
    assert_ne!(row.preview_last, row.preview_first);
    assert_eq!(row.preview, row.preview_last);
}

/// Apply a refresh to `app` that found the changed transcript of its first
/// row unreadable; returns the sessions it skipped.
fn find_first_row_unreadable(app: &mut App) -> SkippedSessions {
    let skipped = SkippedSessions {
        unreadable: HashMap::from([(
            app.conversations()[0].path.clone(),
            FoundSession {
                source: Source::Claude,
                fingerprint: Some(fingerprint(2)),
                has_transient_read_error: false,
            },
        )]),
        ..Default::default()
    };
    app.begin_refresh().unwrap();
    app.finish_refresh(refresh_found(SessionChanges {
        skipped: skipped.clone(),
        ..Default::default()
    }));
    skipped
}

#[test]
fn refresh_hands_listed_unreadable_session_to_next_one() {
    let mut app = app_listing(vec![session("a", "a", 5, 1)]);
    let skipped = find_first_row_unreadable(&mut app);

    let known = app.begin_refresh().unwrap();

    assert_eq!(known.skipped, skipped);
}

#[test]
fn rename_reads_unreadable_session() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["first", "last"]);
    let mut app = home.app();
    find_first_row_unreadable(&mut app);
    app.set_show_last(true);

    app.show_renamed_session(
        0,
        "Renamed",
        &crate::history::provider::RenamedTitle::InTranscript,
    );
    serve_session_refresh(&mut app);

    assert_shows_the_last_message_preview(&app.conversations()[0]);
}

/// The name box open on `app`'s first row, holding `Renamed`.
fn renaming(app: &mut App) {
    app.dialog_mode = DialogMode::Rename {
        session: app.conversations[0].path.clone(),
        input: "Renamed".to_owned(),
        cursor: 7,
    };
}

#[test]
fn rename_whose_read_fails_shows_saved_title() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let mut app = home.app();
    home.refuse_project();
    renaming(&mut app);

    app.show_renamed_session(
        0,
        "Renamed",
        &crate::history::provider::RenamedTitle::InTranscript,
    );

    assert_eq!(app.dialog_mode, DialogMode::None);
    assert_eq!(
        app.conversations()[0].custom_title.as_deref(),
        Some("Renamed")
    );
    assert_eq!(status_text(&app), Some("Session renamed"));
}

#[test]
fn rename_whose_session_is_gone_reports_it_and_keeps_dialog() {
    let home = ClaudeHome::new();
    let path = home.write("a", 5, &["a"]);
    let mut app = home.app();
    std::fs::remove_file(path).unwrap();
    renaming(&mut app);

    app.submit_rename();
    serve_list_change(&mut app);

    assert!(matches!(app.dialog_mode, DialogMode::Rename { .. }));
    let status = status_text(&app);
    assert!(
        status.is_some_and(|status| status.starts_with("Failed to rename: ")),
        "the rename of a gone session reports its failure: {status:?}"
    );
}

#[test]
fn rename_runs_on_background_worker_and_shows_new_title() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let mut app = home.app();
    renaming(&mut app);

    app.submit_rename();
    assert!(
        matches!(app.dialog_mode, DialogMode::Rename { .. }),
        "the rename waits for the background worker"
    );
    serve_list_change(&mut app);

    assert_eq!(app.dialog_mode, DialogMode::None);
    assert_eq!(
        app.conversations()[0].custom_title.as_deref(),
        Some("Renamed")
    );
    assert_eq!(status_text(&app), Some("Session renamed"));
}

/// An app listing sessions `b` and `a` under the confirmation `dialog` for
/// `a`, made from `a`'s path, after a list refresh that removed `a` finished
/// behind the dialog.
fn confirming_for_a_session_a_refresh_removed(dialog: impl FnOnce(PathBuf) -> DialogMode) -> App {
    let gone = session("a", "a", 5, 1);
    let mut app = app_listing(vec![session("b", "b", 10, 1), gone.clone()]);
    app.handle_key(KeyCode::Down, KeyModifiers::NONE, 10);
    app.begin_refresh().unwrap();
    app.dialog_mode = dialog(gone.path.clone());
    app.finish_refresh(refresh_found(SessionChanges {
        removed: vec![gone.path],
        ..Default::default()
    }));
    app
}

#[test]
fn delete_confirmed_after_refresh_removed_its_session_reports_it_not_found() {
    let mut app =
        confirming_for_a_session_a_refresh_removed(|session| DialogMode::ConfirmDelete { session });

    let action = app.handle_key(KeyCode::Char('y'), KeyModifiers::NONE, 10);

    assert!(
        action.is_none(),
        "the confirmation doesn't delete a session the refresh removed"
    );
    assert_eq!(status_text(&app), Some("Session not found"));
}

#[test]
fn rename_confirmed_after_refresh_removed_its_session_reports_it_not_found() {
    let mut app = confirming_for_a_session_a_refresh_removed(|session| DialogMode::Rename {
        session,
        input: "Renamed".to_owned(),
        cursor: 7,
    });

    app.handle_key(KeyCode::Enter, KeyModifiers::NONE, 10);

    assert!(
        app.begin_list_change().is_none(),
        "the confirmation doesn't rename a session the refresh removed"
    );
    assert_eq!(status_text(&app), Some("Session not found"));
}

/// Run the rename or delete `app` hands the background worker, as the
/// worker runs it, on a thread of its own, and hand `app` its outcome.
pub(super) fn serve_list_change(app: &mut App) {
    let change = app
        .begin_list_change()
        .expect("a rename or delete waits for the worker");
    let environment = app.environment.clone();
    let outcome = std::thread::spawn(move || {
        let operation = crate::history::OperationScope::new(
            environment.cache_base(),
            crate::history::Patience::UntilAcquired,
            Arc::default(),
        );
        let outcome = change.make(&operation, environment.clock().as_ref());
        operation.finish().fail_if_low_space().unwrap();
        outcome
    })
    .join()
    .unwrap();
    app.finish_list_change(outcome);
}

/// Run the session refresh `app` begins as the background worker runs it,
/// on a thread of its own, and hand `app` its outcome.
pub(super) fn serve_session_refresh(app: &mut App) {
    let outcome = run_session_refresh(app);
    app.finish_refresh(outcome);
}

/// The outcome of the session refresh `app` begins, run as the background
/// worker runs it, on a thread of its own, before `app` receives it.
pub(super) fn run_session_refresh(
    app: &mut App,
) -> std::result::Result<RefreshOutcome, RefreshFailure> {
    let refresh = app
        .begin_session_refresh()
        .expect("a session refresh begins");
    let environment = app.environment.clone();
    std::thread::spawn(move || {
        let operation = crate::history::OperationScope::new(
            environment.cache_base(),
            crate::history::Patience::UntilAcquired,
            Arc::default(),
        );
        let outcome = refresh.refresh(&operation);
        let ended = operation.finish().fail_if_low_space();
        ended.map_err(RefreshFailure::from).and(outcome)
    })
    .join()
    .unwrap()
}

#[test]
fn session_refresh_discovers_its_sessions_once() {
    let home = ClaudeHome::new();
    let b = home.write("b", 10, &["b"]);
    let a = home.write("a", 5, &["a"]);
    let mut app = home.app();
    // Wait for the search worker's reads of the sessions' texts from the
    // cache: a refresh whose check of the cache meets one of their locks
    // reads under refresh ownership, and discovers the sessions again.
    receive_until(&mut app, |app| !app.is_reading_search_texts());
    app.record_next_step(&a, NextStep::CacheInBackground);
    app.record_next_step(&b, NextStep::CacheInBackground);
    let listings_before = home.times_project_listed();

    serve_session_refresh(&mut app);

    assert_eq!(
        home.times_project_listed() - listings_before,
        1,
        "the sessions share one discovery"
    );
}

/// The listed row of the session `name`.
fn row_named<'a>(app: &'a App, name: &str) -> &'a Conversation {
    app.conversations()
        .iter()
        .find(|row| row.session_id == name)
        .unwrap_or_else(|| panic!("{name} is listed"))
}

#[test]
fn row_waiting_for_another_refresh_is_refreshed_once_it_completes() {
    let home = ClaudeHome::new();
    let cache = admitted_cache();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(TestClock::default());
    home.write("b", 10, &["b"]);
    let a = home.write("a", 5, &["a"]);
    let rows = home.rows(&home.environment());
    let other_refresh =
        RefreshOwnership::acquire_for_test(&another_rearview(cache.path(), clock.clone())).unwrap();
    let environment = home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock);
    let mut app = app_reading(rows, environment);
    app.record_next_step(
        &a,
        NextStep::AwaitRefresh(AwaitedRefresh::AnotherRearview(OtherRearview::Refreshing)),
    );
    home.append(&a, 6, "written during the other refresh");

    app.expire_awaited_refresh_check_for_test();
    app.check_awaited_refresh();
    assert!(
        app.is_waiting_for_another_rearview(),
        "the row waits while the other refresh runs"
    );
    assert!(!app.is_session_refresh_requested());

    drop(other_refresh);
    app.expire_awaited_refresh_check_for_test();
    app.check_awaited_refresh();
    assert!(!app.is_waiting_for_another_rearview());
    serve_session_refresh(&mut app);

    assert_eq!(row_named(&app, "a").message_count, 2);
    assert_eq!(listed_names(&app), ["b", "a"]);
}

#[test]
fn load_and_refresh_canonicalise_root_alone_whatever_sub_agent_count() {
    let single = directories_canonicalised(1);
    let multiple = directories_canonicalised(4);

    let root = std::slice::from_ref(&single.root);
    assert_eq!(
        single.cold_load,
        [single.cache_directory.clone(), single.root.clone()],
        "a cold load canonicalises the cache directory and the root once each"
    );
    assert_eq!(
        single.warm_load, root,
        "a warm load canonicalises the root its sessions are keyed under once"
    );
    assert_eq!(
        single.refresh, root,
        "a refresh canonicalises the root once"
    );
    assert_eq!(
        (
            multiple.cold_load.len(),
            multiple.warm_load.len(),
            multiple.refresh.len()
        ),
        (2, 1, 1),
        "four sessions of four sub-agents each canonicalise the same number of paths as one session: {multiple:?}"
    );
}

/// The directories one session root's loads and refresh canonicalise.
#[derive(Debug)]
struct Canonicalised {
    root: PathBuf,
    cache_directory: PathBuf,
    cold_load: Vec<PathBuf>,
    warm_load: Vec<PathBuf>,
    refresh: Vec<PathBuf>,
}

/// The directories a cold load, a warm load, and a list refresh after one
/// session gained a message canonicalise, in a home of `sessions` sessions
/// with `sessions` sub-agents each.
fn directories_canonicalised(sessions: usize) -> Canonicalised {
    use crate::history::provider::walk::test_support::CountingCanonicaliser;
    let home = ClaudeHome::new();
    let transcripts: Vec<PathBuf> = (0..sessions)
        .map(|session| {
            let transcript = home.write(&format!("s{session}"), 1, &["a question"]);
            for agent in 0..sessions {
                home.write_subagent(&transcript, &format!("a{agent}"), 1, &["a task"]);
            }
            transcript
        })
        .collect();
    let canonicaliser = Arc::new(CountingCanonicaliser::default());
    let environment = home.environment().with_canonicaliser(canonicaliser.clone());
    let cache_directory = environment.cache_base().path().to_path_buf();
    let since = |earlier: usize| canonicaliser.canonicalised()[earlier..].to_vec();

    let rows = home.rows(&environment);
    let cold_load = since(0);
    assert!(rows.iter().all(|row| row.subagents.len() == sessions));
    home.rows(&environment);
    let warm_load = since(cold_load.len());
    home.append(&transcripts[0], 2, "a follow-up");
    let mut app = app_reading(rows, environment);
    serve_list_refresh(&mut app, TimeFilter::default());
    let refresh = since(cold_load.len() + warm_load.len());
    assert_eq!(
        app.conversations().len(),
        sessions,
        "the refresh lists every session"
    );
    Canonicalised {
        root: home.root().path,
        cache_directory,
        cold_load,
        warm_load,
        refresh,
    }
}

/// Messages from 12:30 on the day [`ClaudeHome::write`] writes them.
pub(super) fn window_from_half_past_noon() -> TimeFilter {
    TimeFilter {
        after: Some(
            chrono::Utc
                .with_ymd_and_hms(2026, 10, 1, 12, 30, 0)
                .unwrap()
                .with_timezone(&crate::clock::Zone::System),
        ),
        before: None,
    }
}

/// An app after [`refresh_a_new_session_with_an_old_copy`], with its
/// sessions and their cache.
pub(super) struct RefreshedNewSession {
    pub(super) app: App,
    /// True when the list showed `new` after the refresh whose writes failed.
    pub(super) listed_new_after_failure: bool,
    home: ClaudeHome,
    pub(super) new: PathBuf,
    _cache: TemporaryCacheDirectory,
}

/// A list `Ctrl+R` under a window from 12:30 whose writes fail before any
/// session is parsed, while the cache has a copy from before the window of
/// `new`, a session the list does not show, and `new`'s transcript gained a
/// message at `minute`, when it was last written. Then commits succeed again
/// and the user presses `Ctrl+R` again.
pub(super) fn refresh_a_new_session_with_an_old_copy(minute: u32) -> RefreshedNewSession {
    let home = ClaudeHome::new();
    let cache = admitted_cache();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(TestClock::default());
    let environment = home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock);
    home.write("listed", 40, &["inside the window"]);
    let rows = home.rows(&environment);
    let new = home.write("new", 10, &["before the window"]);
    home.rows(&environment);
    home.append(&new, minute, "added since the copy");
    let added = chrono::Utc
        .with_ymd_and_hms(2026, 10, 1, 12, minute, 0)
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&new)
        .unwrap()
        .set_modified(added.into())
        .unwrap();
    let mut app = app_reading(rows, environment);
    let window = window_from_half_past_noon();
    app.set_list_window(window);

    fail_owner_commits(cache.path());
    serve_list_refresh(&mut app, window);
    let listed_new_after_failure = app.conversations().iter().any(|row| row.path == new);
    assert!(
        !app.store.is_refresh_pending(&new),
        "the new session whose write failed waits for a change or the user's refresh"
    );

    allow_owner_commits(cache.path());
    serve_list_refresh(&mut app, window);
    RefreshedNewSession {
        app,
        listed_new_after_failure,
        home,
        new,
        _cache: cache,
    }
}

#[test]
fn new_session_with_old_copy_outside_window_is_listed_once_refreshed_with_message_inside_it() {
    let refreshed = refresh_a_new_session_with_an_old_copy(50);

    assert!(
        refreshed.listed_new_after_failure,
        "the refresh whose writes failed lists the session by its transcript's last write"
    );
    assert_eq!(listed_names(&refreshed.app), ["new", "listed"]);
}

#[test]
fn new_session_still_outside_window_once_refreshed_is_skipped_until_it_changes() {
    let RefreshedNewSession {
        mut app,
        listed_new_after_failure,
        home,
        new,
        _cache,
    } = refresh_a_new_session_with_an_old_copy(20);
    assert!(
        !listed_new_after_failure,
        "the refresh whose writes failed doesn't list the session"
    );
    assert_eq!(listed_names(&app), ["listed"]);
    let known = app.begin_refresh().expect("a list refresh begins");
    drop(app);

    let refreshed = home.rows(&home.environment());
    let current = refreshed
        .iter()
        .find(|row| row.path == new)
        .and_then(|row| row.fingerprint);
    assert_eq!(
        known
            .skipped
            .unlisted
            .get(&new)
            .and_then(|found| found.fingerprint),
        current,
        "the session is recorded as unlisted at the revision its refresh read"
    );
}

/// A list `Ctrl+R` under a window from 12:30 whose write of `new`'s resumed
/// read fails, while the cache has a copy from before the window of `new`,
/// a session the list does not show, and its transcript gained a message at
/// `minute`: the list shows the older copy exactly when that message falls
/// inside the window.
#[test]
fn new_session_whose_resumed_write_fails_is_listed_by_messages_it_parsed() {
    for (minute, is_inside) in [(50, true), (20, false)] {
        let home = ClaudeHome::new();
        let cache = admitted_cache();
        let clock: Arc<dyn crate::clock::Clock> = Arc::new(TestClock::default());
        let environment =
            home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock);
        home.write("listed", 40, &["inside the window"]);
        let rows = home.rows(&environment);
        let new = home.write("new", 10, &["before the window"]);
        home.rows(&environment);
        home.append(&new, minute, "added since the copy");
        let mut app = app_reading(rows, environment);
        let window = window_from_half_past_noon();
        app.set_list_window(window);
        crate::history::sqlite_cache::refresh::tests::fail_session_row_writes(cache.path());

        serve_list_refresh(&mut app, window);

        assert_eq!(
            app.conversations().iter().any(|row| row.path == new),
            is_inside,
            "the session whose write failed is listed exactly when its message at \
             12:{minute} falls inside the window"
        );
        assert!(
            app.store.has_failed_refresh(&new),
            "the session with its message at 12:{minute} waits for a change after its \
             failed refresh"
        );
    }
}

/// The next step of `row`'s failed refresh, at its transcripts' stamp now.
fn failed_refresh_of(row: &Conversation) -> NextStep {
    use crate::history::sqlite_cache::{FoundMessages, WriteFailure};
    NextStep::RefreshOnChange(Box::new(WriteFailure {
        revision: crate::history::provider::walk::session_stamp(&row.path, &row.subagents),
        subagents: row.subagents.clone(),
        found: FoundMessages::InRow,
        error: "injected write failure".to_owned(),
    }))
}

/// The list over `sessions` written in `home`, through an environment on
/// `clock`, each session recorded as a failed refresh.
fn app_with_failed_refreshes(
    home: &ClaudeHome,
    clock: &Arc<TestClock>,
    sessions: &[PathBuf],
) -> App {
    let environment = home.environment_on(Arc::clone(clock) as Arc<dyn crate::clock::Clock>);
    let rows = home.rows(&environment);
    let mut app = app_reading(rows.clone(), environment);
    for row in rows.iter().filter(|row| sessions.contains(&row.path)) {
        app.record_next_step(&row.path, failed_refresh_of(row));
    }
    app
}

/// After a failed refresh, the TUI waits for input at most until the next
/// check of the failed session's transcripts.
#[test]
fn idle_wait_after_a_failed_refresh_lasts_until_the_next_check() {
    let home = ClaudeHome::new();
    let clock = Arc::new(TestClock::default());
    let session = home.write("a", 5, &["a"]);
    let mut app = app_with_failed_refreshes(&home, &clock, &[session]);

    app.check_failed_refreshes();

    assert!(
        app.idle_wait() <= Duration::from_secs(1),
        "the wait ends by the next check: {:?}",
        app.idle_wait()
    );
}

/// One check of failed refreshes stops at its limit; the next check resumes
/// after the last session the first one checked, and wraps to the first
/// session.
#[test]
fn failed_refresh_check_resumes_after_last_session_checked_and_wraps_to_first() {
    use super::session_store::FAILED_REFRESH_TRANSCRIPTS_PER_CHECK as LIMIT;
    let home = ClaudeHome::new();
    let clock = Arc::new(TestClock::default());
    let sessions: Vec<PathBuf> = (0..LIMIT + 3)
        .map(|index| home.write(&format!("s{index:02}"), 5, &["a"]))
        .collect();
    let mut app = app_with_failed_refreshes(&home, &clock, &sessions);
    let (first, past_limit) = (&sessions[0], &sessions[LIMIT]);
    home.append(past_limit, 6, "a change");

    app.check_failed_refreshes();
    assert!(
        !app.store.is_refresh_pending(past_limit),
        "the first check stops at its limit, before the changed session"
    );
    home.append(first, 6, "a change");
    clock.advance(Duration::from_secs(1));
    app.check_failed_refreshes();

    assert!(
        app.store.is_refresh_pending(past_limit),
        "the next check resumes after the last session the first one checked"
    );
    assert!(
        app.store.is_refresh_pending(first),
        "the next check wraps to the first session"
    );
}

/// One check of failed refreshes counts each sub-agent transcript toward its
/// limit, and checks at least one session whose transcripts pass it.
#[test]
fn failed_refresh_check_counts_subagent_transcripts_toward_its_limit() {
    use super::session_store::FAILED_REFRESH_TRANSCRIPTS_PER_CHECK as LIMIT;
    let home = ClaudeHome::new();
    let clock = Arc::new(TestClock::default());
    let sessions: Vec<PathBuf> = ["s0", "s1"]
        .into_iter()
        .map(|name| {
            let session = home.write(name, 5, &["a"]);
            for agent in 0..LIMIT {
                home.write_subagent(&session, &format!("a{agent:02}"), 5, &["a task"]);
            }
            session
        })
        .collect();
    let mut app = app_with_failed_refreshes(&home, &clock, &sessions);
    for session in &sessions {
        home.append(session, 6, "a change");
    }

    app.check_failed_refreshes();

    assert_eq!(
        (
            app.store.is_refresh_pending(&sessions[0]),
            app.store.is_refresh_pending(&sessions[1]),
        ),
        (true, false),
        "the check stops after the first session, whose {} transcripts pass the limit",
        LIMIT + 1
    );
}

/// A session whose refresh failed, waiting for another rearview's refresh,
/// is read again once that refresh ends, though its transcripts didn't
/// change.
#[test]
fn failed_refresh_waiting_for_another_rearviews_refresh_is_read_again_when_it_ends() {
    let home = ClaudeHome::new();
    let clock = Arc::new(TestClock::default());
    let session = home.write("a", 5, &["a"]);
    let mut app = app_with_failed_refreshes(&home, &clock, std::slice::from_ref(&session));
    app.await_refresh_for_test(
        [session.clone()],
        AwaitedRefresh::AnotherRearview(OtherRearview::Refreshing),
    );

    app.expire_awaited_refresh_check_for_test();
    app.check_awaited_refresh();

    assert!(
        app.store.is_refresh_pending(&session),
        "the session is read again once the other rearview's refresh ends"
    );
}

/// A session refresh that failed as a whole is judged by the stamps its
/// worker took, the row's sub-agent transcripts included: a sub-agent
/// transcript written between the worker's stamp and the failure's arrival
/// reads as a change at the next check.
#[test]
fn session_refresh_failed_as_a_whole_keeps_the_stamps_its_worker_took() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["a question"]);
    let helper = home.write_subagent(&a, "helper", 5, &["a task"]);
    let mut app = home.app();
    home.append(&a, 6, "a later question");
    app.record_next_step(&a, NextStep::CacheInBackground);
    let refresh = app
        .begin_session_refresh()
        .expect("a session refresh begins");
    let environment = app.environment.clone();
    fail_acquisitions(environment.cache_base().path());
    let outcome = std::thread::spawn(move || {
        let operation = crate::history::OperationScope::new(
            environment.cache_base(),
            crate::history::Patience::UntilAcquired,
            Arc::default(),
        );
        refresh.refresh(&operation)
    })
    .join()
    .unwrap();
    assert!(outcome.is_err(), "the refresh fails at taking ownership");
    home.append(&helper, 7, "a later task");

    app.finish_refresh(outcome);
    app.check_failed_refreshes();

    assert!(
        app.store.is_refresh_pending(&a),
        "the sub-agent transcript written after the worker's stamp reads as a change"
    );
}

#[test]
fn session_refresh_removes_rows_now_gone_or_empty_and_keeps_failed_reads() {
    let home = ClaudeHome::new();
    let cache = admitted_cache();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(TestClock::default());
    let gone = home.write("gone", 40, &["gone"]);
    let empty = home.write("empty", 30, &["empty"]);
    let failed = home.write_in("-tmp-unreadable", "failed", 20, &["failed"]);
    let listed = home.write("listed", 10, &["listed"]);
    let rows = home.rows(&home.environment());
    let environment = home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock);
    let mut app = app_reading(rows, environment);
    for path in [&gone, &empty, &failed, &listed] {
        app.record_next_step(path, NextStep::CacheInBackground);
    }

    std::fs::remove_file(&gone).unwrap();
    std::fs::write(&empty, "").unwrap();
    home.refuse(failed.parent().unwrap());
    serve_session_refresh(&mut app);

    assert_eq!(listed_names(&app), ["failed", "listed"]);
}

/// Replace the session cache database in `cache` with a text file, and
/// delete its write-ahead log and shared-memory files.
fn replace_database_with_text(cache: &Path) {
    let database = cache.join(crate::history::sqlite_cache::DATABASE_FILE_NAME);
    for suffix in ["-wal", "-shm"] {
        let mut companion = database.clone().into_os_string();
        companion.push(suffix);
        match std::fs::remove_file(&companion) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            removed => removed.unwrap(),
        }
    }
    std::fs::write(&database, "not a database").unwrap();
}

#[test]
fn unreadable_cache_database_requests_session_refresh_that_reports_error() {
    let home = ClaudeHome::new();
    let cache = admitted_cache();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(TestClock::default());
    let session = home.write("a", 5, &["a"]);
    let environment = home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock);
    let rows = home.rows(&environment);
    // Replace the cache before the app exists: the app's search text reader
    // opens it on a thread of its own, and SQLite on Windows opens `-wal`
    // and `-shm` without delete sharing.
    replace_database_with_text(cache.path());
    let mut app = app_reading(rows, environment);

    app.enter_view_mode(80);

    assert!(
        app.store.is_refresh_pending(&session),
        "the read of an unreadable cache requests the session's refresh"
    );
    serve_session_refresh(&mut app);
    assert_eq!(
        status_text(&app),
        Some("Refresh failed: Session cache database error: file is not a database"),
        "the session refresh over an unreadable cache reports the database error"
    );
}

#[test]
fn only_sessions_opened_out_of_date_wait_for_refresh() {
    let home = ClaudeHome::new();
    let cache = admitted_cache();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(TestClock::default());
    let b = home.write("b", 10, &["b"]);
    let a = home.write("a", 5, &["a"]);
    let environment =
        home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock.clone());
    let rows = home.rows(&environment);
    home.append(&a, 6, "written after the cache");
    let other_refresh =
        RefreshOwnership::acquire_for_test(&another_rearview(cache.path(), clock)).unwrap();
    let mut app = app_reading(rows, environment);

    for _ in 0..2 {
        app.enter_view_mode(80);
        app.exit_view_mode();
        app.handle_key(KeyCode::Down, KeyModifiers::NONE, 10);
    }

    assert!(app.store.is_refresh_pending(&a));
    assert!(
        !app.store.is_refresh_pending(&b),
        "the cache served b, so it doesn't wait for the refresh"
    );
    drop(other_refresh);
}

#[test]
fn open_requested_before_completion_check_opens_requested_session() {
    let home = ClaudeHome::new();
    home.write("newer", 20, &["newer"]);
    let requested = home.write("older", 10, &["older"]);
    let mut app = home.app();
    home.append(&requested, 30, "written last");
    app.record_next_step(
        &requested,
        NextStep::AwaitRefresh(AwaitedRefresh::AnotherRearview(OtherRearview::Refreshing)),
    );
    app.handle_key(KeyCode::Down, KeyModifiers::NONE, 10);
    assert!(app.request_open());

    app.expire_awaited_refresh_check_for_test();
    app.check_awaited_refresh();
    assert!(crate::tui::app::test_waits::finish_pending_open(
        &mut app, 80
    ));

    let AppMode::View(state) = app.app_mode() else {
        panic!("a session opens: {:?}", status_text(&app));
    };
    assert_eq!(state.conversation_path, requested);
}

#[test]
fn session_refresh_waits_while_delete_confirmation_is_open() {
    let home = ClaudeHome::new();
    home.write("b", 10, &["b"]);
    let a = home.write("a", 5, &["a"]);
    let mut app = home.app();
    std::fs::remove_file(&a).unwrap();
    app.record_next_step(&a, NextStep::CacheInBackground);
    app.handle_key(KeyCode::Down, KeyModifiers::NONE, 10);
    app.dialog_mode = DialogMode::ConfirmDelete { session: a.clone() };

    assert!(app.begin_session_refresh().is_none());
    assert_eq!(listed_names(&app), ["b", "a"]);
    assert_eq!(
        selected_name(&app),
        Some("a"),
        "the confirmation applies to the session it asked about"
    );

    app.dialog_mode = DialogMode::None;
    serve_session_refresh(&mut app);

    assert_eq!(listed_names(&app), ["b"]);
}

#[test]
fn rows_waiting_for_this_processs_own_refresh_dont_report_another_rearview() {
    let home = ClaudeHome::new();
    let cache = tempfile::tempdir().unwrap();
    let a = home.write("a", 5, &["a"]);
    let rows = home.rows(&home.environment());
    let environment = home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    );
    let own_refresh = RefreshOwnership::acquire_for_test(environment.cache_base()).unwrap();
    let mut app = app_reading(rows, environment);
    app.record_next_step(&a, NextStep::AwaitRefresh(AwaitedRefresh::ThisProcess));

    assert!(app.is_awaiting_refresh());
    assert!(!app.is_waiting_for_another_rearview());
    app.expire_awaited_refresh_check_for_test();
    app.check_awaited_refresh();
    assert!(
        app.is_awaiting_refresh(),
        "the row waits while this process's refresh runs"
    );
    drop(own_refresh);
}

#[test]
fn session_that_cannot_be_read_again_keeps_its_row() {
    let home = ClaudeHome::new();
    home.write("b", 10, &["b"]);
    let a = home.write("a", 5, &["a"]);
    let mut app = home.app();
    home.refuse_project();
    app.record_next_step(&a, NextStep::CacheInBackground);

    serve_session_refresh(&mut app);

    assert_eq!(listed_names(&app), ["b", "a"]);
    assert_eq!(status_text(&app), None, "nothing is counted as removed");
}

#[test]
fn session_its_agent_no_longer_finds_is_removed_when_read_again() {
    let home = ClaudeHome::new();
    home.write("b", 10, &["b"]);
    let a = home.write("a", 5, &["a"]);
    let mut app = home.app();
    std::fs::remove_file(&a).unwrap();
    app.record_next_step(&a, NextStep::CacheInBackground);

    serve_session_refresh(&mut app);

    assert_eq!(listed_names(&app), ["b"]);
}

#[test]
fn failed_refresh_keeps_list_and_reports_why() {
    let mut app = app_listing(vec![session("b", "b", 10, 1), session("a", "a", 5, 1)]);
    app.begin_refresh().unwrap();

    app.finish_refresh(Err(
        AppError::ConfigError("no home directory".to_owned()).into()
    ));

    assert_eq!(listed_names(&app), ["b", "a"]);
    assert_eq!(
        status_text(&app),
        Some("Refresh failed: Configuration error: no home directory")
    );
    assert!(!app.is_refreshing());
}

#[test]
fn refresh_thread_that_stops_without_outcome_reports_it_once() {
    let mut app = app_listing(vec![session("a", "a", 5, 1)]);
    app.begin_refresh().unwrap();

    app.finish_refresh(Err(AppError::RefreshStopped.into()));

    assert_eq!(
        status_text(&app),
        Some("Refresh failed: it stopped before finishing")
    );
}

#[test]
fn refresh_that_finishes_in_viewer_applies_back_in_list() {
    let mut app = app_listing(vec![session("a", "a", 5, 1)]);
    app.begin_refresh().unwrap();
    app.app_mode = AppMode::View(ViewState::initial(
        PathBuf::from("/sessions/a.jsonl"),
        Some(Source::Claude),
        Some("a".to_owned()),
        ToolDisplayMode::Hidden,
        false,
    ));

    app.finish_refresh(refresh_found(SessionChanges {
        updated: vec![new_session(session("c", "c", 20, 1))],
        ..Default::default()
    }));
    assert_eq!(app.conversations().len(), 1);
    assert!(app.is_refreshing());

    app.app_mode = AppMode::List;
    app.apply_finished_refresh();

    assert_eq!(listed_names(&app), ["c", "a"]);
    assert!(!app.is_refreshing());
}

#[test]
fn refresh_replaces_ignored_terms_and_keeps_launch_filters() {
    let mut app = app_listing(vec![session("a", "a", 5, 1)]);
    let since = FilterTerm::new("since", "2026-10-01 00:00");
    app.set_active_filters(vec![since.clone()]);
    app.add_active_filter(FilterTerm::new("Codex", "3 ignored: compressed sessions"));

    let refreshed = FilterTerm::new("Codex", "4 ignored: compressed sessions");
    app.apply_session_changes(SessionChanges {
        ignored: vec![refreshed.clone()],
        ..Default::default()
    });

    assert_eq!(
        app.active_filters().collect::<Vec<_>>(),
        [&since, &refreshed]
    );
}

#[test]
fn ctrl_l_counts_loaded_sessions_missing_earlier_turns_as_rows_change() {
    let mut deleted = session("d", "d", 6, 4);
    deleted.is_missing_earlier_turns = true;
    let deleted_path = deleted.path.clone();
    let mut app = app_listing(vec![deleted, session("a", "a", 5, 1)]);
    assert_eq!(
        app.active_filters().collect::<Vec<_>>(),
        [&FilterTerm::new(
            "Claude",
            "1 session missing earlier turns"
        )]
    );

    finish_deleting(&mut app, &deleted_path);
    assert!(!app.has_active_filters(), "a list delete recounts");

    let mut missing = session("b", "b", 5, 2);
    missing.is_missing_earlier_turns = true;
    let mut also_missing = session("c", "c", 5, 3);
    also_missing.is_missing_earlier_turns = true;
    app.apply_session_changes(SessionChanges {
        updated: vec![new_session(missing), new_session(also_missing)],
        ..Default::default()
    });
    assert_eq!(
        app.active_filters().collect::<Vec<_>>(),
        [&FilterTerm::new(
            "Claude",
            "2 sessions missing earlier turns"
        )]
    );

    app.apply_session_changes(SessionChanges {
        removed: vec![PathBuf::from("/sessions/c.jsonl")],
        ..Default::default()
    });
    assert_eq!(
        app.active_filters().collect::<Vec<_>>(),
        [&FilterTerm::new(
            "Claude",
            "1 session missing earlier turns"
        )]
    );
}

#[test]
fn title_stored_beside_transcript_retitles_its_row() {
    let mut app = app_listing(vec![session("a", "a", 5, 1)]);

    let applied = app.apply_session_changes(SessionChanges {
        external_titles: vec![(
            Source::Claude,
            HashMap::from([("a".to_owned(), SessionTitle::Custom("Retitled".to_owned()))]),
        )],
        ..Default::default()
    });

    assert_eq!(applied.changed, 1);
    assert_eq!(
        app.conversations()[0].custom_title.as_deref(),
        Some("Retitled")
    );
}

#[test]
fn refresh_that_finds_nothing_changed_reports_nothing() {
    let listed = session("a", "a", 5, 1);
    let mut app = app_listing(vec![listed.clone()]);
    app.begin_refresh().unwrap();

    app.finish_refresh(refresh_found(SessionChanges {
        external_titles: vec![(
            Source::Claude,
            HashMap::from([("other".to_owned(), SessionTitle::Custom("x".to_owned()))]),
        )],
        ..Default::default()
    }));

    assert_eq!(status_text(&app), None);
    assert_eq!(listed_names(&app), ["a"]);
}

#[test]
fn summary_names_each_kind_of_change_it_counted() {
    let summary = |new, changed, removed| {
        AppliedChanges {
            new,
            changed,
            removed,
        }
        .summary()
    };

    assert_eq!(
        summary(3, 1, 1).as_deref(),
        Some("3 new · 1 changed · 1 removed")
    );
    assert_eq!(summary(0, 2, 0).as_deref(), Some("2 changed"));
    assert_eq!(summary(0, 0, 0), None);
}

#[test]
fn ctrl_r_in_list_asks_for_refresh() {
    let mut app = app_listing(vec![session("a", "a", 5, 1)]);

    let action = app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL, 10);

    assert!(matches!(action, Some(Action::Refresh)));
    assert_eq!(app.query(), "", "the key does not type into the query");
}
