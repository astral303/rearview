use super::semantic_test_helpers::*;
use super::*;
use crate::clock::TestClock;
use crate::history::environment::test_support::{environment_on, test_environment};
use crate::history::workspace::tests::workspace_at_home;
use crate::history::{AgentFilter, Conversation, LoadProgress, Source};
use chrono::{Local, TimeZone};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn conversation(project: Option<&str>, project_dir: &str, uuid: &str, text: &str) -> Conversation {
    Conversation {
        source: crate::history::Source::Claude,
        subagents: Vec::new(),
        session_id: uuid.to_owned(),
        path: PathBuf::from(format!("/tmp/claude-projects/{project_dir}/{uuid}.jsonl")),
        index: 0,
        timestamp: Local.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap(),
        preview: text.to_string(),
        preview_first: text.to_string(),
        preview_last: text.to_string(),
        full_text: text.to_string(),
        agent_search_text: String::new(),
        thinking_and_tool_call_text: String::new(),
        semantic_turns: vec![text.to_string()],
        semantic_turn_ranges: vec![crate::agent::refs::MessageRange::single(1)],
        search_text_lower: search::normalize_for_search(text),
        project_name: project.map(str::to_string),
        project_path: None,
        cwd: None,
        message_count: 1,
        message_times: crate::history::MessageTimes::default(),
        message_text_starts: crate::history::MessageTextStarts::default(),
        assistant_messages: 1,
        parse_errors: Vec::new(),
        summary: None,
        custom_title: None,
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

#[test]
fn mixed_sources_are_identified_and_pi_local_filter_uses_header_cwd() {
    let mut claude = conversation(Some("project"), "-tmp-project", "claude-id", "claude");
    let mut pi = conversation(Some("project"), "ignored", "pi-id", "pi");
    pi.source = crate::history::Source::Pi;
    let pi_workspace = Path::new("/tmp/pi-workspace");
    pi.cwd = Some(pi_workspace.to_path_buf());
    pi.path = PathBuf::from("/tmp/pi-session-directory-override/session.jsonl");
    claude.project_path = Some(PathBuf::from("/tmp/project"));

    let mut app = app(vec![claude, pi], vec![]);
    assert!(app.has_multiple_sources());
    app.list_filters.workspace_filter = true;
    app.list_filters.workspace = Some(workspace_at_home(pi_workspace));
    let filtered = app.filter_indices(0..app.conversations.len());
    assert_eq!(filtered, vec![1]);
}

fn app(conversations: Vec<Conversation>, excluded: Vec<&str>) -> App {
    app_with_options(conversations, excluded, TuiSearchOptions::default())
}

/// The list of `conversations`, on a `clock` the test moves.
fn app_on_clock(conversations: Vec<Conversation>, clock: Arc<TestClock>) -> App {
    App::new_with_options(
        conversations,
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        Vec::new(),
        TuiSearchOptions::default(),
        environment_on(clock),
    )
}

fn app_with_options(
    conversations: Vec<Conversation>,
    excluded: Vec<&str>,
    search_options: TuiSearchOptions,
) -> App {
    App::new_with_options(
        conversations,
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        excluded.into_iter().map(str::to_string).collect(),
        search_options,
        test_environment(Vec::new(), None),
    )
}

fn filtered_projects(app: &App) -> Vec<Option<&str>> {
    app.filtered()
        .iter()
        .map(|&idx| app.conversations()[idx].project_name.as_deref())
        .collect()
}

fn app_with_semantic_mode(conversations: Vec<Conversation>) -> App {
    app_with_options(
        conversations,
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    )
}

#[test]
fn default_app_uses_lexical_search_with_semantic_available() {
    let app = app(vec![], vec![]);

    assert_eq!(app.list_search_mode(), ListSearchMode::Lexical);
    assert!(app.semantic_search.available);
    assert_eq!(app.semantic_search.pending_generation, None);
    assert_eq!(app.semantic_search_error(), None);
    assert!(app.semantic_search.results.is_empty());
    assert!(app.semantic_search.worker_tx.is_none());
    assert!(app.semantic_search.worker_rx.is_none());
}

#[test]
fn configured_search_default_uses_semantic_mode() {
    let app = app_with_options(
        vec![],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );

    assert_eq!(app.list_search_mode(), ListSearchMode::Semantic);
    assert!(app.semantic_search.available);
    assert_eq!(app.semantic_search.pending_generation, None);
    assert_eq!(app.semantic_search_error(), None);
}

#[test]
fn semantic_mode_toggle_switches_from_default_lexical() {
    let mut app = app(vec![], vec![]);
    let generation = app.search_generation();

    app.toggle_list_search_mode();

    assert_eq!(app.list_search_mode(), ListSearchMode::Semantic);
    assert!(app.search_generation() > generation);
}

#[test]
fn semantic_mode_toggle_returns_to_lexical_when_enabled() {
    let mut app = app_with_options(
        vec![],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let generation = app.search_generation();

    app.toggle_list_search_mode();

    assert_eq!(app.list_search_mode(), ListSearchMode::Lexical);
    assert!(app.search_generation() > generation);
}

#[test]
fn exclude_projects_filters_browse_list_exactly() {
    let app = app(
        vec![
            conversation(
                Some("Hidden"),
                "-tmp-hidden",
                "11111111-1111-4111-8111-111111111111",
                "needle",
            ),
            conversation(
                Some("Visible"),
                "-tmp-visible",
                "22222222-2222-4222-8222-222222222222",
                "needle",
            ),
            conversation(
                Some("hidden"),
                "-tmp-lower",
                "33333333-3333-4333-8333-333333333333",
                "needle",
            ),
        ],
        vec!["Hidden"],
    );

    assert_eq!(
        filtered_projects(&app),
        vec![Some("Visible"), Some("hidden")]
    );
}

#[test]
fn exclude_projects_filters_worktrees_by_parent_project() {
    let app = app(
        vec![
            conversation(
                Some("claude-history/exclude-projects"),
                "-tmp-claude-history--worktrees-exclude-projects",
                "11111111-1111-4111-8111-111111111111",
                "needle",
            ),
            conversation(
                Some("other/exclude-projects"),
                "-tmp-other--worktrees-exclude-projects",
                "22222222-2222-4222-8222-222222222222",
                "needle",
            ),
        ],
        vec!["claude-history"],
    );

    assert_eq!(
        filtered_projects(&app),
        vec![Some("other/exclude-projects")]
    );
}

#[test]
fn exclude_projects_filters_search_results() {
    let mut app = app(
        vec![
            conversation(
                Some("Hidden"),
                "-tmp-hidden",
                "11111111-1111-4111-8111-111111111111",
                "shared needle",
            ),
            conversation(
                Some("Visible"),
                "-tmp-visible",
                "22222222-2222-4222-8222-222222222222",
                "shared needle",
            ),
        ],
        vec!["Hidden"],
    );

    app.query = "needle".to_string();
    app.update_filter();

    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
}

#[test]
fn exclude_projects_apply_before_workspace_filter() {
    let mut app = app(
        vec![
            conversation(
                Some("Hidden"),
                "-tmp-project",
                "11111111-1111-4111-8111-111111111111",
                "needle",
            ),
            conversation(
                Some("Visible"),
                "-tmp-project",
                "22222222-2222-4222-8222-222222222222",
                "needle",
            ),
        ],
        vec!["Hidden"],
    );
    app.list_filters.workspace_filter = true;
    app.list_filters.workspace = Some(workspace_at_home(Path::new("/tmp/project")));
    app.update_filter();

    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
}

#[test]
fn uuid_lookup_bypasses_excluded_projects() {
    let uuid = "11111111-1111-4111-8111-111111111111";
    let mut app = app(
        vec![conversation(Some("Hidden"), "-tmp-hidden", uuid, "needle")],
        vec!["Hidden"],
    );
    assert!(app.filtered().is_empty());

    app.query = uuid.to_string();
    app.update_filter();
    assert_eq!(filtered_projects(&app), vec![Some("Hidden")]);

    app.query.clear();
    app.update_filter();
    assert!(app.filtered().is_empty());
    assert_eq!(app.conversations().len(), 1);
    assert_eq!(app.searchable.len(), 1);
}

#[test]
fn stale_response_with_current_generation_but_old_mode_is_ignored() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );

    let (tx, rx) = mpsc::channel();
    app.search_rx = rx;
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(7);
    app.filtered.clear();
    app.selected = None;

    tx.send(SearchResponse {
        filtered: vec![0],
        generation: 7,
        mode: ListSearchMode::Lexical,
        evidence: HashMap::new(),
        lines: ResultLines::default(),
        is_exact_literal: false,
    })
    .unwrap();

    assert!(!app.receive_search_results());
    assert!(app.filtered().is_empty());
    assert_eq!(app.selected(), None);
}

#[test]
fn semantic_empty_query_preserves_default_browse_behavior() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );

    app.query.clear();
    app.dispatch_search();

    assert_eq!(app.list_search_mode(), ListSearchMode::Semantic);
    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
    assert_eq!(app.semantic_search_error(), None);
    assert!(app.semantic_search.worker_tx.is_none());
    assert!(app.semantic_search.worker_rx.is_none());
}

#[test]
fn semantic_effectively_empty_query_preserves_default_browse_behavior() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );

    app.set_query_for_test("\"\"");
    app.dispatch_search();

    assert_eq!(app.list_search_mode(), ListSearchMode::Semantic);
    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
    assert_eq!(app.semantic_search_error(), None);
    assert!(app.semantic_search.worker_tx.is_none());
    assert!(app.semantic_search.worker_rx.is_none());
}

#[test]
fn stale_semantic_response_is_ignored_while_lexical_mode_is_active() {
    let mut app = app(vec![], vec![]);
    let (_request_tx, request_rx) = mpsc::channel();
    let (response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(_request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.search_generation.advance_to(3);
    app.semantic_search.pending_generation = Some(3);
    drop(request_rx);

    send_semantic_complete_response(
        &response_tx,
        3,
        vec![0],
        HashMap::new(),
        SemanticProgress::Complete,
    );

    assert!(!app.receive_search_results());
    assert!(app.filtered().is_empty());
    assert_eq!(app.selected(), None);
    assert_eq!(app.semantic_search.pending_generation, Some(3));
}

#[test]
fn semantic_response_after_mode_toggle_is_ignored() {
    let mut app = app_with_semantic_mode(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    let (_request_tx, request_rx, response_tx) = connect_semantic_search_channels(&mut app);
    app.query = "needle".to_string();
    app.dispatch_search();
    drop(request_rx);
    let semantic_generation = app.search_generation();

    app.toggle_list_search_mode();
    assert_eq!(app.list_search_mode(), ListSearchMode::Lexical);
    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);

    send_semantic_complete_response(
        &response_tx,
        semantic_generation,
        vec![0],
        HashMap::from([(0, test_semantic_metadata(0, "stale"))]),
        SemanticProgress::Complete,
    );

    // The return value covers both channels, and the toggle dispatched a
    // lexical search of its own, so a `false` here would depend on that search
    // not having answered yet. What the stale response must leave untouched is
    // the semantic state below.
    app.receive_search_results();

    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
    assert!(app.semantic_search.results.is_empty());
    assert_eq!(app.semantic_search.pending_generation, None);
}

#[test]
fn current_generation_semantic_response_is_ignored_while_lexical_mode_is_active() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (_request_tx, request_rx) = mpsc::channel();
    let (response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(_request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.list_search_mode = ListSearchMode::Lexical;
    app.search_generation.advance_to(7);
    app.filtered = vec![0];
    app.selected = Some(0);
    drop(request_rx);

    send_semantic_complete_response(
        &response_tx,
        7,
        Vec::new(),
        HashMap::from([(0, test_semantic_metadata(0, "stale"))]),
        SemanticProgress::Complete,
    );

    assert!(!app.receive_search_results());
    assert_eq!(app.filtered(), &[0]);
    assert_eq!(app.selected(), Some(0));
    assert!(app.semantic_search.results.is_empty());
}

#[test]
fn stale_semantic_response_with_old_generation_is_ignored() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (_request_tx, request_rx) = mpsc::channel();
    let (response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(_request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(3);
    app.semantic_search.pending_generation = Some(3);
    app.filtered.clear();
    app.selected = None;
    drop(request_rx);

    send_semantic_complete_response(
        &response_tx,
        2,
        vec![0],
        HashMap::from([(0, test_semantic_metadata(0, "stale"))]),
        SemanticProgress::Complete,
    );

    assert!(!app.receive_search_results());
    assert!(app.filtered().is_empty());
    assert_eq!(app.selected(), None);
    assert!(app.semantic_search.results.is_empty());
    assert_eq!(app.semantic_search.pending_generation, Some(3));
}

fn drain_semantic_commands(
    rx: &mpsc::Receiver<SemanticWorkerCommand>,
) -> Vec<SemanticWorkerCommand> {
    let mut commands = Vec::new();
    while let Ok(command) = rx.try_recv() {
        commands.push(command);
    }
    commands
}

fn last_semantic_search(commands: &[SemanticWorkerCommand]) -> Option<(u64, &str, u64, u64, bool)> {
    commands.iter().rev().find_map(|command| match command {
        SemanticWorkerCommand::Search {
            generation,
            query,
            corpus_version,
            scope_version,
            prewarm,
            ..
        } => Some((
            *generation,
            query.raw(),
            *corpus_version,
            *scope_version,
            *prewarm,
        )),
        _ => None,
    })
}

fn last_semantic_scope(commands: &[SemanticWorkerCommand]) -> Option<(u64, u64, Vec<usize>)> {
    commands.iter().rev().find_map(|command| match command {
        SemanticWorkerCommand::UpdateScope {
            corpus_version,
            scope_version,
            indices,
        } => Some((*corpus_version, *scope_version, indices.as_ref().clone())),
        _ => None,
    })
}

fn app_with_single_visible_conversation_and_semantic_worker() -> (
    App,
    mpsc::Receiver<SemanticWorkerCommand>,
    mpsc::Sender<crate::tui::semantic_worker::SemanticSearchMessage>,
) {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (request_tx, request_rx, response_tx) = connect_semantic_search_channels(&mut app);
    drop(request_tx);
    (app, request_rx, response_tx)
}

#[test]
fn query_typed_during_prewarm_searches_on_the_worker_that_prewarmed() {
    let (mut app, request_rx, response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();
    app.search_generation.advance_to(7);
    app.semantic_search.prewarm_generation = Some(7);
    app.semantic_search.pending_generation = Some(7);
    app.query = "needle".to_string();
    response_tx
        .send(
            crate::tui::semantic_worker::SemanticSearchMessage::Complete(
                crate::tui::semantic_worker::SemanticSearchResponse {
                    generation: 7,
                    filtered: vec![0],
                    metadata: HashMap::new(),
                    error: None,
                    progress: SemanticProgress::Complete,
                    prewarm: true,
                    without_turns: Default::default(),
                },
            ),
        )
        .unwrap();

    app.receive_search_results();

    assert_eq!(
        last_semantic_search(&drain_semantic_commands(&request_rx)).map(|search| search.1),
        Some("needle"),
        "the query's search goes to the worker that finished the prewarm"
    );
}

/// The app's state once the semantic worker's thread ended, a spinner's
/// delay later: whether the receive changed what shows, the semantic status,
/// the search's status and whether search work is in flight.
fn state_after_semantic_worker_ended(
    app: &mut App,
    worker: (
        mpsc::Receiver<SemanticWorkerCommand>,
        mpsc::Sender<crate::tui::semantic_worker::SemanticSearchMessage>,
    ),
) -> (bool, Option<String>, Option<String>, bool) {
    drop(worker);
    let applied = app.receive_search_results();
    app.clock().sleep(SPINNER_DELAY);
    (
        applied,
        app.semantic_status_text(),
        app.search_status_text(),
        app.has_search_work_in_flight(),
    )
}

#[test]
fn semantic_worker_ended_during_search_shows_sem_failed_with_nothing_in_flight() {
    let (mut app, request_rx, response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();
    app.query = "needle".to_string();
    app.dispatch_search();
    assert_eq!(app.semantic_status_text(), None, "the search runs");

    let state = state_after_semantic_worker_ended(&mut app, (request_rx, response_tx));

    assert_eq!(
        state,
        (true, Some("sem failed".to_string()), None, false),
        "the search in flight ends as failed, without a spinner"
    );
}

#[test]
fn semantic_worker_ended_during_prewarm_shows_sem_failed_with_nothing_in_flight() {
    let (mut app, request_rx, response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();
    app.invalidate_search_generation();
    app.prewarm_semantic_cache();
    assert!(
        app.semantic_search.prewarm_generation.is_some(),
        "the prewarm runs"
    );

    let state = state_after_semantic_worker_ended(&mut app, (request_rx, response_tx));

    assert_eq!(
        state,
        (true, Some("sem failed".to_string()), None, false),
        "the prewarm in flight ends as failed, without a spinner"
    );
}

#[test]
fn query_after_semantic_worker_ended_searches_on_new_worker_and_isnt_failed() {
    let (mut app, request_rx, response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();
    app.query = "needle".to_string();
    app.dispatch_search();
    state_after_semantic_worker_ended(&mut app, (request_rx, response_tx));
    assert!(
        app.semantic_search.worker_tx.is_none() && app.semantic_search.worker_rx.is_none(),
        "the ended worker is dropped, so the next query starts a new one"
    );
    // The new worker, in place of a thread that would load the model.
    let (_request_tx, request_rx, _response_tx) = connect_semantic_search_channels(&mut app);

    app.query = "needles".to_string();
    app.dispatch_search();

    assert_eq!(
        (
            last_semantic_search(&drain_semantic_commands(&request_rx)).map(|search| search.1),
            app.semantic_status_text(),
        ),
        (Some("needles"), None),
        "the query searches on the new worker and isn't shown as failed"
    );
}

#[test]
fn semantic_nonempty_query_dispatches_worker_request() {
    let (mut app, request_rx, _response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();

    app.query = "needle".to_string();
    app.dispatch_search();

    let commands = drain_semantic_commands(&request_rx);
    let request = last_semantic_search(&commands).expect("semantic search");
    assert_eq!(app.list_search_mode(), ListSearchMode::Semantic);
    assert!(app.semantic_search.available);
    assert_eq!(app.semantic_search.pending_generation, Some(request.0));
    assert_eq!(request.1, "needle");
    assert!(!request.4);
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, SemanticWorkerCommand::UpdateCorpus { .. }))
    );
    assert_eq!(last_semantic_scope(&commands).unwrap().2, vec![0]);
    assert_eq!(app.semantic_search_error(), None);
}

#[test]
fn semantic_search_dispatches_lexical_fallback() {
    let (mut app, request_rx, _response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();
    let (search_tx, search_rx) = SearchCommands::observed();
    app.search_tx = search_tx;
    app.query = "needle".to_string();

    app.dispatch_search();

    assert!(last_semantic_search(&drain_semantic_commands(&request_rx)).is_some());
    let SearchCommand::Search {
        query,
        generation,
        mode,
    } = search_rx.try_recv().unwrap()
    else {
        panic!("expected lexical fallback search");
    };
    assert_eq!(query, "needle");
    assert_eq!(generation, app.search_generation());
    assert_eq!(mode, ListSearchMode::Semantic);
}

#[test]
fn semantic_keypress_dispatches_immediately() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (request_tx, request_rx) = mpsc::channel();
    let (_response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    let previous_generation = app.search_generation();

    app.handle_key(KeyCode::Char('n'), KeyModifiers::NONE, 10);

    let commands = drain_semantic_commands(&request_rx);
    let request = last_semantic_search(&commands).expect("semantic search");
    assert_eq!(app.query(), "n");
    assert_eq!(app.cursor_pos(), 1);
    assert_eq!(app.search_generation(), previous_generation + 1);
    assert_eq!(app.semantic_search.pending_generation, Some(request.0));
    assert_eq!(app.semantic_search.pending_status, None);
    assert_eq!(app.semantic_activity_status_text(), None);
    assert_eq!(request.1, "n");
    assert!(!request.4);
}

#[test]
fn load_progress_outlives_appended_batches_and_ends_with_loading() {
    let mut app = App::new_loading_with_options(
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        ListFilters::default(),
        TuiSearchOptions {
            default_mode: ListSearchMode::Lexical,
        },
        test_environment(Vec::new(), None),
    );
    let codex = LoadProgress {
        source: Source::Codex,
        done: 1,
        total: 2,
    };

    app.report_load_progress(codex);
    app.append_conversations(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);

    assert!(matches!(
        app.loading_state(),
        LoadingState::Loading { loaded: 1, progress: Some(progress) } if *progress == codex
    ));

    app.finish_loading();

    assert!(matches!(app.loading_state(), LoadingState::Ready));
}

#[test]
fn finish_loading_dispatches_buffered_semantic_query() {
    let mut app = App::new_loading_with_options(
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        ListFilters::default(),
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
        test_environment(Vec::new(), None),
    );
    app.append_conversations(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    let (request_tx, request_rx) = mpsc::channel();
    let (_response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.query = "needle".to_string();
    app.cursor_pos = app.query.chars().count();

    app.finish_loading();

    let commands = drain_semantic_commands(&request_rx);
    let request = last_semantic_search(&commands).expect("semantic search");
    assert_eq!(request.1, "needle");
    assert!(!request.4);
    assert_eq!(app.semantic_search.pending_generation, Some(request.0));
}

#[test]
fn semantic_dispatch_after_loading_keeps_snapshot_aligned() {
    let mut app = App::new_loading_with_options(
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        ListFilters::default(),
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
        test_environment(Vec::new(), None),
    );
    app.append_conversations(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    assert!(app.conversations_snapshot.is_empty());
    let (request_tx, request_rx) = mpsc::channel();
    let (_response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(request_tx);
    app.semantic_search.worker_rx = Some(response_rx);

    app.finish_loading();

    let commands = drain_semantic_commands(&request_rx);
    let corpus = commands
        .iter()
        .find_map(|command| match command {
            SemanticWorkerCommand::UpdateCorpus { conversations, .. } => Some(conversations),
            _ => None,
        })
        .expect("semantic corpus");
    assert_eq!(corpus[0].semantic_turns, vec!["needle"]);
}

#[test]
fn semantic_keypress_preserves_browse_rows_while_pending() {
    let (mut app, request_rx, _response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();

    app.handle_key(KeyCode::Char('n'), KeyModifiers::NONE, 10);

    assert!(last_semantic_search(&drain_semantic_commands(&request_rx)).is_some());
    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
    assert_eq!(app.selected(), Some(0));
}

#[test]
fn semantic_search_worker_returns_lexical_fallback() {
    let app = app_with_options(
        vec![
            conversation(
                Some("Emoji"),
                "-tmp-emoji",
                "11111111-1111-4111-8111-111111111111",
                "emoji picker",
            ),
            conversation(
                Some("Other"),
                "-tmp-other",
                "22222222-2222-4222-8222-222222222222",
                "unrelated",
            ),
        ],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let worker = spawn_search_worker(Arc::new(TestClock::default()));
    let (tx, rx) = (worker.commands, worker.results);
    tx.send(SearchCommand::UpdateData {
        conversations: app.conversations_snapshot.clone(),
        searchable: Arc::new(app.searchable.clone()),
    })
    .unwrap();
    tx.send(SearchCommand::Search {
        query: "emoji".to_string(),
        generation: 7,
        mode: ListSearchMode::Semantic,
    })
    .unwrap();

    let response = rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap();

    assert_eq!(response.filtered, vec![0]);
    assert_eq!(response.generation, 7);
    assert_eq!(response.mode, ListSearchMode::Semantic);
}

/// A semantic query of quoted phrases alone: the search worker answers it
/// as exact matches, newest first within the list's filters, and the
/// semantic worker doesn't get a search.
#[test]
fn quoted_only_semantic_query_shows_search_workers_exact_matches_newest_first() {
    let row = |project, uuid, text, day| {
        let mut row = conversation(Some(project), &format!("-tmp-{project}"), uuid, text);
        row.timestamp = Local.with_ymd_and_hms(2026, 5, day, 12, 0, 0).unwrap();
        row
    };
    let mut app = app_with_options(
        vec![
            row(
                "old",
                "11111111-1111-4111-8111-111111111111",
                "a title sentinel",
                1,
            ),
            row(
                "new",
                "22222222-2222-4222-8222-222222222222",
                "a title sentinel",
                2,
            ),
            row(
                "hidden",
                "33333333-3333-4333-8333-333333333333",
                "a title sentinel",
                3,
            ),
            row(
                "other",
                "44444444-4444-4444-8444-444444444444",
                "unrelated",
                4,
            ),
        ],
        vec!["hidden"],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (request_tx, request_rx, _response_tx) = connect_semantic_search_channels(&mut app);
    drop(request_tx);

    app.query = "\"title sentinel\"".to_string();
    app.dispatch_search();
    app.settle_search_for_test();

    assert_eq!(
        app.filtered,
        vec![1, 0],
        "the list shows the hits in scope, newest first"
    );
    for index in [0, 1] {
        let explanation = &app.semantic_result_metadata(index).unwrap().explanation;
        assert_eq!(
            (
                explanation.quality_label,
                explanation.evidence_preview.as_str()
            ),
            ("exact", "a title sentinel"),
            "each hit is an exact match showing its phrase"
        );
    }
    assert!(
        app.semantic_result_metadata(2).is_none(),
        "the hit the list's filters hide doesn't get a preview"
    );
    assert!(
        last_semantic_search(&drain_semantic_commands(&request_rx)).is_none(),
        "the semantic worker doesn't get a search"
    );
    assert!(!app.has_search_work_in_flight());
}

/// A quoted-only semantic hit previews the first range of its lexical
/// evidence, with context on each side, when the row's preview doesn't
/// contain its phrase.
#[test]
fn quoted_only_semantic_hit_previews_its_first_evidence_range() {
    let mut row = conversation(
        Some("body"),
        "-tmp-body",
        "11111111-1111-4111-8111-111111111111",
        "unrelated preview",
    );
    row.full_text = format!(
        "{} the title sentinel {} the title sentinel again",
        "opening ".repeat(20),
        "middle ".repeat(20)
    );
    row.search_text_lower = search::normalize_for_search(&row.full_text);
    let mut app = app_with_options(
        vec![row],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    connect_semantic_search_channels(&mut app);

    app.query = "\"title sentinel\"".to_string();
    app.dispatch_search();
    app.settle_search_for_test();

    let evidence = app.lexical_evidence(0).expect("the hit has evidence");
    let texts = evidence.texts(&app.conversations()[0]);
    let &(start, end) = evidence.context_ranges.first().unwrap();
    let first_range = texts.slice(start..end).into_owned();
    let preview = &app
        .semantic_result_metadata(0)
        .unwrap()
        .explanation
        .evidence_preview;
    assert!(
        first_range.contains("title sentinel") && preview.contains(first_range.as_str()),
        "the preview shows the evidence's first range: {preview:?}"
    );
    assert!(
        preview.starts_with('…') && preview.ends_with('…'),
        "the preview cuts the text on each side: {preview:?}"
    );
}

#[test]
fn semantic_search_applies_lexical_fallback_while_pending() {
    let mut app = app_with_options(
        vec![
            conversation(
                Some("Emoji"),
                "-tmp-emoji",
                "11111111-1111-4111-8111-111111111111",
                "emoji picker",
            ),
            conversation(
                Some("Other"),
                "-tmp-other",
                "22222222-2222-4222-8222-222222222222",
                "unrelated",
            ),
        ],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (tx, rx) = mpsc::channel();
    app.search_rx = rx;
    app.search_generation.advance_to(7);
    app.semantic_search.pending_generation = Some(7);
    app.semantic_search.results = HashMap::from([(1, test_semantic_metadata(1, "old"))]);
    app.filtered = vec![1];
    app.selected = Some(0);
    tx.send(SearchResponse {
        filtered: vec![0],
        generation: 7,
        mode: ListSearchMode::Semantic,
        evidence: HashMap::new(),
        lines: ResultLines::default(),
        is_exact_literal: false,
    })
    .unwrap();

    assert!(app.receive_search_results());
    assert_eq!(app.filtered(), &[0]);
    assert_eq!(app.selected(), Some(0));
    assert!(app.semantic_search.results.is_empty());
}

#[test]
fn empty_lexical_fallback_doesnt_clear_rows_while_semantic_search_is_pending() {
    let mut app = app_with_semantic_mode(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    let (tx, rx) = mpsc::channel();
    app.search_rx = rx;
    app.search_generation.advance_to(7);
    app.semantic_search.pending_generation = Some(7);
    app.semantic_search.results = HashMap::from([(0, test_semantic_metadata(0, "old"))]);
    app.filtered = vec![0];
    app.selected = Some(0);
    tx.send(SearchResponse {
        filtered: Vec::new(),
        generation: 7,
        mode: ListSearchMode::Semantic,
        evidence: HashMap::new(),
        lines: ResultLines::default(),
        is_exact_literal: false,
    })
    .unwrap();

    assert!(!app.receive_search_results());
    assert_eq!(app.filtered(), &[0]);
    assert_eq!(app.selected(), Some(0));
    assert!(app.semantic_search.results.contains_key(&0));
}

#[test]
fn semantic_search_ignores_lexical_fallback_after_completion() {
    let mut app = app_with_semantic_mode(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    let (tx, rx) = mpsc::channel();
    app.search_rx = rx;
    app.search_generation.advance_to(7);
    app.semantic_search.pending_generation = None;
    app.filtered = vec![0];
    app.selected = Some(0);
    tx.send(SearchResponse {
        filtered: Vec::new(),
        generation: 7,
        mode: ListSearchMode::Semantic,
        evidence: HashMap::new(),
        lines: ResultLines::default(),
        is_exact_literal: false,
    })
    .unwrap();

    assert!(!app.receive_search_results());
    assert_eq!(app.filtered(), &[0]);
    assert_eq!(app.selected(), Some(0));
}

#[test]
fn semantic_keypress_does_not_clone_full_corpus_on_ui_thread() {
    let conversations = (0..150)
        .map(|index| {
            conversation(
                Some("Visible"),
                &format!("-tmp-visible-{index}"),
                &format!("22222222-2222-4222-8222-{index:012}"),
                "needle",
            )
        })
        .collect::<Vec<_>>();
    let mut app = app_with_options(
        conversations,
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let snapshot = app.conversations_snapshot.clone();
    let (request_tx, request_rx) = mpsc::channel();
    let (_response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(request_tx);
    app.semantic_search.worker_rx = Some(response_rx);

    app.handle_key(KeyCode::Char('n'), KeyModifiers::NONE, 10);

    let commands = drain_semantic_commands(&request_rx);
    let corpus = commands
        .iter()
        .find_map(|command| match command {
            SemanticWorkerCommand::UpdateCorpus { conversations, .. } => Some(conversations),
            _ => None,
        })
        .expect("semantic corpus");
    assert_eq!(corpus.len(), 150);
    for (index, conversation) in corpus.iter().enumerate() {
        assert!(Arc::ptr_eq(conversation, &snapshot[index]));
    }
    let request = last_semantic_search(&commands).expect("semantic search");
    assert_eq!(request.1, "n");
}

#[test]
fn semantic_mode_prewarms_cache_without_query() {
    let (mut app, request_rx, _response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();
    app.invalidate_search_generation();

    app.prewarm_semantic_cache();

    let commands = drain_semantic_commands(&request_rx);
    let request = last_semantic_search(&commands).expect("semantic prewarm request");
    assert_eq!(request.1, "");
    assert!(request.4);
    assert_eq!(last_semantic_scope(&commands).unwrap().2, vec![0]);
    assert_eq!(app.semantic_search.pending_generation, Some(request.0));
}

#[test]
fn semantic_request_after_refresh_uses_refreshed_conversations() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (request_tx, request_rx) = mpsc::channel();
    let (_response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.apply_session_changes(crate::history::SessionChanges {
        updated: vec![crate::history::UpdatedSession {
            row: conversation(
                Some("Added"),
                "-tmp-added",
                "33333333-3333-4333-8333-333333333333",
                "needle",
            ),
            replaces_listed_row: false,
            next: crate::history::NextStep::Settled,
        }],
        ..Default::default()
    });

    app.query = "needle".to_string();
    app.dispatch_search();

    let commands = drain_semantic_commands(&request_rx);
    let corpus = commands
        .iter()
        .filter_map(|command| match command {
            SemanticWorkerCommand::UpdateCorpus { conversations, .. } => Some(conversations),
            _ => None,
        })
        .next_back()
        .expect("semantic corpus");
    let mut projects = corpus
        .iter()
        .map(|conversation| conversation.project_name.clone())
        .collect::<Vec<_>>();
    projects.sort();
    assert_eq!(
        projects,
        vec![Some("Added".to_owned()), Some("Visible".to_owned())]
    );
}

#[test]
fn semantic_query_keeps_existing_metadata_while_pending() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    app.list_search_mode = ListSearchMode::Semantic;
    app.semantic_search.results = HashMap::from([(0, test_semantic_metadata(0, "old"))]);
    let (request_tx, request_rx) = mpsc::channel();
    let (_response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(request_tx);
    app.semantic_search.worker_rx = Some(response_rx);

    app.query = "needle".to_string();
    app.dispatch_search();

    let commands = drain_semantic_commands(&request_rx);
    assert!(last_semantic_search(&commands).is_some());
    assert!(app.semantic_search.results.contains_key(&0));
}

#[test]
fn semantic_scope_indices_apply_scope() {
    let mut app = app_with_options(
        vec![
            conversation(
                Some("Hidden"),
                "-tmp-hidden",
                "11111111-1111-4111-8111-111111111111",
                "hidden",
            ),
            conversation(
                Some("Visible"),
                "-tmp-visible",
                "22222222-2222-4222-8222-222222222222",
                "visible",
            ),
            conversation(
                Some("Other"),
                "-tmp-other",
                "33333333-3333-4333-8333-333333333333",
                "other",
            ),
        ],
        vec!["Hidden"],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    app.list_filters.workspace = Some(workspace_at_home(Path::new("/tmp/visible")));
    app.list_filters.workspace_filter = true;

    let indices = app.semantic_scope_indices();
    assert_eq!(indices.as_ref(), &vec![1]);
}

#[test]
fn semantic_response_applies_ranked_indices_and_metadata() {
    let mut app = app_with_options(
        vec![
            conversation(
                Some("Visible"),
                "-tmp-visible",
                "22222222-2222-4222-8222-222222222222",
                "needle",
            ),
            conversation(
                Some("Other"),
                "-tmp-other",
                "33333333-3333-4333-8333-333333333333",
                "other",
            ),
        ],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (_request_tx, request_rx) = mpsc::channel();
    let (response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(_request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(7);
    app.search_started_at = Some(app.clock().now());
    app.semantic_search.pending_generation = Some(7);
    app.filtered.clear();
    app.selected = None;
    drop(request_rx);
    let metadata = HashMap::from([(1, test_semantic_metadata(1, "visible preview"))]);

    send_semantic_complete_response(
        &response_tx,
        7,
        vec![1],
        metadata,
        SemanticProgress::Complete,
    );

    assert!(app.receive_search_results());
    assert_eq!(app.filtered(), &[1]);
    assert_eq!(app.selected(), Some(0));
    assert_eq!(app.semantic_search.pending_generation, None);
    assert!(app.search_started_at.is_none());
    assert_eq!(
        app.semantic_search.results[&1].explanation.evidence_preview,
        "visible preview"
    );
    assert_eq!(app.semantic_search.results[&1].score_breakdown.hybrid, 1.0);
}

/// A semantic search in flight on generation 7 with both channels under the
/// test's control: the lexical fallback and the worker's completion.
fn semantic_search_in_flight() -> (
    App,
    mpsc::Sender<SearchResponse>,
    mpsc::Sender<SemanticSearchMessage>,
) {
    let mut app = app_with_options(
        vec![
            conversation(
                Some("Visible"),
                "-tmp-visible",
                "22222222-2222-4222-8222-222222222222",
                "needle",
            ),
            conversation(
                Some("Other"),
                "-tmp-other",
                "33333333-3333-4333-8333-333333333333",
                "other",
            ),
        ],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (fallback_tx, fallback_rx) = mpsc::channel();
    let (request_tx, request_rx) = mpsc::channel();
    let (response_tx, response_rx) = mpsc::channel();
    app.search_rx = fallback_rx;
    app.semantic_search.worker_tx = Some(request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(7);
    app.search_started_at = Some(app.clock().now());
    app.semantic_search.pending_generation = Some(7);
    app.filtered.clear();
    app.selected = None;
    drop(request_rx);
    (app, fallback_tx, response_tx)
}

fn send_semantic_fallback(fallback_tx: &mpsc::Sender<SearchResponse>, filtered: Vec<usize>) {
    fallback_tx
        .send(SearchResponse {
            filtered,
            generation: 7,
            mode: ListSearchMode::Semantic,
            evidence: HashMap::new(),
            lines: ResultLines::default(),
            is_exact_literal: false,
        })
        .unwrap();
}

#[test]
fn semantic_fallback_keeps_spinner_until_semantic_result_arrives() {
    let (mut app, fallback_tx, response_tx) = semantic_search_in_flight();

    send_semantic_fallback(&fallback_tx, vec![0, 1]);
    assert!(app.receive_search_results());
    assert_eq!(app.filtered(), &[0, 1]);
    assert!(app.search_started_at.is_some());

    send_semantic_complete_response(
        &response_tx,
        7,
        vec![1],
        HashMap::new(),
        SemanticProgress::Complete,
    );
    assert!(app.receive_search_results());
    assert_eq!(app.filtered(), &[1]);
    assert!(app.search_started_at.is_none());
}

#[test]
fn new_keystroke_restarts_elapsed_seconds() {
    let clock = Arc::new(TestClock::default());
    let mut app = app_on_clock(
        vec![conversation(Some("project"), "-tmp-project", "id", "m1")],
        clock.clone(),
    );
    app.search_started_at = Some(clock.now());
    clock.advance(Duration::from_secs(5));

    app.set_query_for_test("m1");
    app.dispatch_search();

    assert_eq!(
        app.search_started_at,
        Some(clock.now()),
        "a dispatched search records its start"
    );
}

#[test]
fn rows_answer_previous_query_until_new_results_land() {
    let mut app = app(
        vec![conversation(
            Some("project"),
            "-tmp-project",
            "id",
            "needle",
        )],
        vec![],
    );
    let (search_tx, _search_rx) = SearchCommands::observed();
    let (response_tx, response_rx) = mpsc::channel();
    app.search_tx = search_tx;
    app.search_rx = response_rx;
    app.set_query_for_test("needle");
    assert_eq!(app.shown_results_query(), "needle");

    app.query = "needle x".to_string();
    app.dispatch_search();
    assert_eq!(app.shown_results_query(), "needle");

    response_tx
        .send(SearchResponse {
            filtered: vec![],
            generation: app.search_generation(),
            mode: ListSearchMode::Lexical,
            evidence: HashMap::new(),
            lines: ResultLines::default(),
            is_exact_literal: false,
        })
        .unwrap();
    assert!(app.receive_search_results());
    assert_eq!(app.shown_results_query(), "needle x");
}

/// A lexical app with the results for `needle` on screen and both search
/// channels under the test's control.
fn lexical_app_showing_needle() -> (
    App,
    search_worker::ObservedCommands,
    mpsc::Sender<SearchResponse>,
) {
    let mut app = app(
        vec![conversation(
            Some("project"),
            "-tmp-project",
            "id",
            "needle",
        )],
        vec![],
    );
    let (search_tx, search_rx) = SearchCommands::observed();
    let (response_tx, response_rx) = mpsc::channel();
    app.search_tx = search_tx;
    app.search_rx = response_rx;
    app.query = "needle".to_string();
    app.dispatch_search();
    search_rx
        .try_recv()
        .expect("the first dispatch sends a search");
    response_tx
        .send(SearchResponse {
            filtered: vec![0],
            generation: app.search_generation(),
            mode: ListSearchMode::Lexical,
            evidence: HashMap::new(),
            lines: ResultLines::default(),
            is_exact_literal: false,
        })
        .unwrap();
    assert!(app.receive_search_results());
    (app, search_rx, response_tx)
}

#[test]
fn backspacing_to_shown_results_query_abandons_search_and_keeps_rows() {
    let (mut app, search_rx, response_tx) = lexical_app_showing_needle();
    app.query = "needle a".to_string();
    app.dispatch_search();
    let abandoned = app.search_generation();
    search_rx
        .try_recv()
        .expect("a changed query dispatches a search");
    assert!(app.search_started_at.is_some());

    app.query = "needle ".to_string();
    app.dispatch_search();

    assert!(search_rx.try_recv().is_err());
    assert!(app.search_started_at.is_none());
    assert_eq!(app.filtered(), &[0]);
    assert_eq!(app.shown_results_query(), "needle");

    response_tx
        .send(SearchResponse {
            filtered: vec![],
            generation: abandoned,
            mode: ListSearchMode::Lexical,
            evidence: HashMap::new(),
            lines: ResultLines::default(),
            is_exact_literal: false,
        })
        .unwrap();
    assert!(!app.receive_search_results());
    assert_eq!(app.filtered(), &[0]);
}

#[test]
fn backspacing_to_shown_results_query_abandons_semantic_search_too() {
    let mut app = app_with_semantic_mode(vec![
        conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        ),
        conversation(
            Some("Other"),
            "-tmp-other",
            "33333333-3333-4333-8333-333333333333",
            "other",
        ),
    ]);
    let (_request_tx, _request_rx, response_tx) = connect_semantic_search_channels(&mut app);
    let (search_tx, _search_rx) = SearchCommands::observed();
    let (fallback_tx, fallback_rx) = mpsc::channel();
    app.search_tx = search_tx;
    app.search_rx = fallback_rx;
    app.query = "needle".to_string();
    app.dispatch_search();
    send_semantic_complete_response(
        &response_tx,
        app.search_generation(),
        vec![0],
        HashMap::new(),
        SemanticProgress::Complete,
    );
    assert!(app.receive_search_results());
    assert_eq!(app.filtered(), &[0]);

    app.query = "needle a".to_string();
    app.dispatch_search();
    let abandoned = app.search_generation();
    assert_eq!(app.semantic_search.pending_generation, Some(abandoned));

    app.query = "needle".to_string();
    app.dispatch_search();

    assert_eq!(app.semantic_search.pending_generation, None);
    assert!(app.search_started_at.is_none());
    assert_eq!(app.filtered(), &[0]);

    fallback_tx
        .send(SearchResponse {
            filtered: vec![0, 1],
            generation: abandoned,
            mode: ListSearchMode::Semantic,
            evidence: HashMap::new(),
            lines: ResultLines::default(),
            is_exact_literal: false,
        })
        .unwrap();
    send_semantic_complete_response(
        &response_tx,
        abandoned,
        vec![1],
        HashMap::new(),
        SemanticProgress::Complete,
    );
    assert!(!app.receive_search_results());
    assert_eq!(app.filtered(), &[0]);
}

/// A semantic search's lexical placeholder is not the answer to its query, so
/// returning to that query runs the semantic search again.
#[test]
fn backspacing_to_semantic_placeholder_doesnt_abandon_search() {
    let mut app = app_with_semantic_mode(vec![
        conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        ),
        conversation(
            Some("Other"),
            "-tmp-other",
            "33333333-3333-4333-8333-333333333333",
            "other",
        ),
    ]);
    let (_request_tx, request_rx, _response_tx) = connect_semantic_search_channels(&mut app);
    let (search_tx, _search_rx) = SearchCommands::observed();
    let (fallback_tx, fallback_rx) = mpsc::channel();
    app.search_tx = search_tx;
    app.search_rx = fallback_rx;
    app.query = "needle".to_string();
    app.dispatch_search();
    fallback_tx
        .send(SearchResponse {
            filtered: vec![0],
            generation: app.search_generation(),
            mode: ListSearchMode::Semantic,
            evidence: HashMap::new(),
            lines: ResultLines::default(),
            is_exact_literal: false,
        })
        .unwrap();
    assert!(app.receive_search_results());
    assert_eq!(app.shown_results_query(), "needle");
    drain_semantic_commands(&request_rx);

    app.query = "needle a".to_string();
    app.dispatch_search();
    drain_semantic_commands(&request_rx);

    app.query = "needle".to_string();
    app.dispatch_search();

    let commands = drain_semantic_commands(&request_rx);
    let (generation, query, ..) =
        last_semantic_search(&commands).expect("the placeholder is not the answer");
    assert_eq!(query, "needle");
    assert_eq!(generation, app.search_generation());
    assert_eq!(app.semantic_search.pending_generation, Some(generation));
    assert!(app.search_started_at.is_some());
}

#[test]
fn panic_on_search_worker_resumes_where_results_are_received() {
    use crate::clock::Clock;
    /// A clock whose wall time panics: the search worker reads it before
    /// each search.
    struct WallTimePanics(TestClock);
    impl Clock for WallTimePanics {
        fn wall(&self) -> chrono::DateTime<chrono::Utc> {
            panic!("the search panicked")
        }
        fn zone(&self) -> crate::clock::Zone {
            self.0.zone()
        }
        fn now(&self) -> crate::clock::Moment {
            self.0.now()
        }
        fn sleep(&self, duration: std::time::Duration) {
            self.0.sleep(duration);
        }
    }
    let mut app = app(
        vec![conversation(
            Some("project"),
            "-tmp-project",
            "id",
            "needle",
        )],
        vec![],
    );
    let worker = search_worker::spawn_search_worker(Arc::new(WallTimePanics(TestClock::default())));
    app.search_tx = worker.commands;
    app.search_rx = worker.results;
    app.search_thread = worker.thread;
    app.search_lines_rx = worker.lines;
    app.texts_held_rx = worker.texts_held;
    app.search_generation = worker.generation;
    app.set_query_for_test("needle");
    app.dispatch_search();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let received = loop {
        let received = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            app.receive_search_results()
        }));
        if received.is_err() || std::time::Instant::now() >= deadline {
            break received;
        }
        std::thread::yield_now();
    };

    let panic = received.expect_err("the search worker's panic resumes");
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"the search panicked"),
        "the panic that resumes is the search's"
    );
}

/// A lexical app whose search commands land on the returned receiver, with
/// `needle` already dispatched and its command drained.
fn lexical_app_with_needle_dispatched() -> (App, search_worker::ObservedCommands) {
    let mut app = app(
        vec![conversation(
            Some("project"),
            "-tmp-project",
            "id",
            "needle",
        )],
        vec![],
    );
    let (search_tx, search_rx) = SearchCommands::observed();
    app.search_tx = search_tx;
    app.set_query_for_test("needle");
    app.dispatch_search();
    search_rx
        .try_recv()
        .expect("the first dispatch sends a search");
    (app, search_rx)
}

#[test]
fn keystroke_that_leaves_trimmed_query_unchanged_doesnt_restart_search() {
    let (mut app, search_rx) = lexical_app_with_needle_dispatched();
    let started_at = app.search_started_at;

    app.set_query_for_test("needle ");
    app.dispatch_search();

    assert!(search_rx.try_recv().is_err());
    assert_eq!(app.search_started_at, started_at);
}

#[test]
fn same_query_dispatches_again_after_results_are_invalidated() {
    let (mut app, search_rx) = lexical_app_with_needle_dispatched();

    app.invalidate_search_generation();
    app.dispatch_search();

    assert!(search_rx.try_recv().is_ok());
}

#[test]
fn mode_toggle_dispatches_same_query_again() {
    let (mut app, request_rx, _response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();
    let (search_tx, search_rx) = SearchCommands::observed();
    app.search_tx = search_tx;
    app.set_query_for_test("needle");
    app.dispatch_search();
    drain_semantic_commands(&request_rx);
    search_rx
        .try_recv()
        .expect("the semantic dispatch sends a lexical placeholder");

    app.toggle_list_search_mode();

    let SearchCommand::Search { mode, .. } = search_rx.try_recv().unwrap() else {
        panic!("expected a lexical search after the toggle");
    };
    assert_eq!(mode, ListSearchMode::Lexical);
}

#[test]
fn semantic_fallback_arriving_after_semantic_result_is_dropped() {
    let (mut app, fallback_tx, response_tx) = semantic_search_in_flight();

    send_semantic_complete_response(
        &response_tx,
        7,
        vec![1],
        HashMap::new(),
        SemanticProgress::Complete,
    );
    assert!(app.receive_search_results());
    assert_eq!(app.filtered(), &[1]);
    assert!(app.search_started_at.is_none());

    send_semantic_fallback(&fallback_tx, vec![0, 1]);
    assert!(!app.receive_search_results());
    assert_eq!(app.filtered(), &[1]);
    assert!(app.search_started_at.is_none());
}

#[test]
fn semantic_empty_query_clears_error() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );

    app.toggle_list_search_mode();
    app.semantic_search.error = Some("failed".to_string());

    app.query.clear();
    app.dispatch_search();

    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
    assert_eq!(app.semantic_search_error(), None);
}

#[test]
fn semantic_uuid_query_uses_uuid_lookup_and_clears_unsupported_error() {
    let uuid = "11111111-1111-4111-8111-111111111111";
    let mut app = app_with_options(
        vec![conversation(Some("Hidden"), "-tmp-hidden", uuid, "needle")],
        vec!["Hidden"],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    app.toggle_list_search_mode();
    app.semantic_search.error = Some("failed".to_string());

    app.query = uuid.to_string();
    app.dispatch_search();

    assert_eq!(filtered_projects(&app), vec![Some("Hidden")]);
    assert_eq!(app.semantic_search_error(), None);
    assert!(app.semantic_search.worker_tx.is_none());
    assert!(app.semantic_search.worker_rx.is_none());
}

#[test]
fn semantic_progress_messages_update_activity_status_text() {
    let mut app = app_with_semantic_mode(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    let (_request_tx, request_rx, response_tx) = connect_semantic_search_channels(&mut app);
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(7);
    app.semantic_search.pending_generation = Some(7);
    drop(request_rx);

    send_semantic_progress_response(
        &response_tx,
        7,
        SemanticProgress::Embedding {
            completed: 1,
            total: 2,
        },
    );

    assert!(app.receive_search_results());
    assert_eq!(app.semantic_status_text(), None);
    assert_eq!(
        app.semantic_activity_status_text().as_deref(),
        Some("sem embedding 50%  1/2 chunks")
    );
    assert_eq!(app.semantic_search.pending_generation, Some(7));
}

#[test]
fn clearing_query_preserves_in_flight_prewarm_preparing_status() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(10);
    app.semantic_search.pending_generation = Some(10);
    app.semantic_search.prewarm_generation = Some(9);
    app.semantic_search.prewarm_status = Some(SemanticProgress::InitializingModel);
    app.query = "needle".to_string();

    app.query.clear();
    app.dispatch_search();

    assert_eq!(
        app.semantic_activity_status_text().as_deref(),
        Some("sem preparing embeddings")
    );
}

#[test]
fn clearing_query_preserves_in_flight_prewarm_progress() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(10);
    app.semantic_search.pending_generation = Some(10);
    app.semantic_search.prewarm_generation = Some(9);
    app.semantic_search.prewarm_status = Some(SemanticProgress::Embedding {
        completed: 3,
        total: 10,
    });
    app.query = "needle".to_string();

    app.query.clear();
    app.dispatch_search();

    assert_eq!(
        app.semantic_activity_status_text().as_deref(),
        Some("sem embedding 30%  3/10 chunks")
    );
}

#[test]
fn typing_preserves_query_embedding_activity_until_replacement_reports_progress() {
    for progress in [
        SemanticProgress::InitializingModel,
        SemanticProgress::Embedding {
            completed: 3,
            total: 10,
        },
    ] {
        let mut app = app_with_semantic_mode(vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )]);
        let (_request_tx, _request_rx, response_tx) = connect_semantic_search_channels(&mut app);
        app.semantic_search.prewarm_generation = None;
        app.semantic_search.prewarm_status = None;
        app.set_query_for_test("n");
        app.dispatch_search();
        let original_generation = app.search_generation();
        send_semantic_progress_response(&response_tx, original_generation, progress);
        assert!(app.receive_search_results());
        let activity = app.semantic_activity_status_text();
        assert!(activity.is_some());

        for c in ['e', 'e', 'd'] {
            app.handle_key(KeyCode::Char(c), KeyModifiers::NONE, 10);
            assert_eq!(app.semantic_activity_status_text(), activity);
        }

        send_semantic_complete_response(
            &response_tx,
            original_generation,
            vec![0],
            HashMap::new(),
            SemanticProgress::Complete,
        );
        app.receive_search_results();
        assert_eq!(app.semantic_activity_status_text(), activity);

        send_semantic_progress_response(
            &response_tx,
            app.search_generation(),
            SemanticProgress::Ranking,
        );
        assert!(app.receive_search_results());
        assert_eq!(app.semantic_activity_status_text(), None);
    }
}

#[test]
fn query_ranking_status_does_not_use_activity_bar() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    app.list_search_mode = ListSearchMode::Semantic;
    app.semantic_search.prewarm_generation = None;
    app.semantic_search.prewarm_status = None;
    app.semantic_search.pending_generation = Some(10);
    app.semantic_search.pending_status = Some(SemanticProgress::Ranking);

    assert_eq!(app.semantic_activity_status_text(), None);
}

#[test]
fn prewarm_generation_keeps_search_polling_until_completion() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(10);
    app.semantic_search.prewarm_generation = Some(9);
    app.semantic_search.prewarm_status = Some(SemanticProgress::Embedding {
        completed: 10,
        total: 10,
    });

    assert!(app.has_search_work_in_flight());
}

/// The query and the cancellation token of each search in `commands`.
fn sent_searches(
    commands: Vec<SemanticWorkerCommand>,
) -> Vec<(String, crate::semantic::types::SemanticCancellationToken)> {
    commands
        .into_iter()
        .filter_map(|command| match command {
            SemanticWorkerCommand::Search {
                query,
                cancellation,
                ..
            } => Some((query.raw().to_string(), cancellation)),
            _ => None,
        })
        .collect()
}

const SENT_SEARCH_SESSION_ID: &str = "22222222-2222-4222-8222-222222222222";

/// An app in semantic mode with one session, listed with the session ID
/// [`SENT_SEARCH_SESSION_ID`].
fn semantic_app_with_one_session() -> App {
    app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            SENT_SEARCH_SESSION_ID,
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    )
}

/// A [`semantic_app_with_one_session`] that sent the semantic worker a
/// search for "needle" and awaits it, the worker's end of the command
/// channel, and that search's cancellation token.
fn app_with_sent_semantic_request() -> (
    App,
    mpsc::Receiver<SemanticWorkerCommand>,
    crate::semantic::types::SemanticCancellationToken,
) {
    let mut app = semantic_app_with_one_session();
    let (_request_tx, request_rx, _response_tx) = connect_semantic_search_channels(&mut app);
    app.query = "needle".to_string();
    app.dispatch_search();
    let Some((_, sent_request)) = sent_searches(drain_semantic_commands(&request_rx)).pop() else {
        panic!("the app sends the semantic worker a search");
    };
    (app, request_rx, sent_request)
}

#[test]
fn switching_to_lexical_mode_cancels_the_sent_semantic_request() {
    let (mut app, _worker_commands, sent_request) = app_with_sent_semantic_request();

    app.toggle_list_search_mode();

    assert_eq!(app.list_search_mode, ListSearchMode::Lexical);
    assert!(
        sent_request.is_cancelled(),
        "the semantic request is cancelled"
    );
}

#[test]
fn semantic_search_is_cancelled_by_the_next_query_and_the_next_by_lexical_mode() {
    let mut app = semantic_app_with_one_session();
    let (_request_tx, request_rx, _response_tx) = connect_semantic_search_channels(&mut app);

    app.handle_key(KeyCode::Char('n'), KeyModifiers::NONE, 10);
    app.handle_key(KeyCode::Char('e'), KeyModifiers::NONE, 10);
    let searches = sent_searches(drain_semantic_commands(&request_rx));
    let [(first_query, first), (second_query, second)] = searches.as_slice() else {
        panic!("two semantic searches: {searches:?}");
    };
    let after_second_query = (first.is_cancelled(), second.is_cancelled());
    app.toggle_list_search_mode();

    assert_eq!((first_query.as_str(), second_query.as_str()), ("n", "ne"));
    assert_eq!(
        after_second_query,
        (true, false),
        "the second query cancels the search sent before it, not its own"
    );
    assert!(
        second.is_cancelled(),
        "lexical mode cancels the second query's search"
    );
}

#[test]
fn quoted_only_query_cancels_the_semantic_search_before_it_and_sends_none() {
    let mut app = semantic_app_with_one_session();
    let (_request_tx, request_rx, _response_tx) = connect_semantic_search_channels(&mut app);
    app.handle_key(KeyCode::Char('n'), KeyModifiers::NONE, 10);
    let Some((_, first)) = sent_searches(drain_semantic_commands(&request_rx)).pop() else {
        panic!("`n` sends the semantic worker a search");
    };

    app.set_query_for_test("\"needle\"");
    app.dispatch_search();

    assert!(
        first.is_cancelled(),
        "the quoted-only query cancels the search sent before it"
    );
    assert_eq!(
        sent_searches(drain_semantic_commands(&request_rx)).len(),
        0,
        "the search worker answers the quoted-only query"
    );
}

#[test]
fn leaving_the_tui_cancels_the_sent_semantic_request() {
    let (app, _worker_commands, sent_request) = app_with_sent_semantic_request();

    app.into_conversations();

    assert!(
        sent_request.is_cancelled(),
        "the semantic request is cancelled"
    );
}

#[test]
fn cancelling_sent_requests_reaches_a_request_sent_before_a_worker_restart() {
    let (mut app, _worker_commands, sent_request) = app_with_sent_semantic_request();

    app.reset_semantic_worker();
    app.semantic_search.cancel_sent_requests();

    assert!(
        sent_request.is_cancelled(),
        "the new worker's requests share the token of the old worker's"
    );
}

/// A change to the app, and its name in an assertion's message.
type NamedChange = (&'static str, fn(&mut App));

/// The changes after which the list stops awaiting its semantic search
/// without sending the semantic worker another.
fn changes_that_stop_awaiting_the_semantic_search() -> [NamedChange; 4] {
    [
        ("cleared query", |app| {
            app.set_query_for_test("");
            app.dispatch_search();
        }),
        ("session ID query", |app| {
            app.set_query_for_test(SENT_SEARCH_SESSION_ID);
            app.dispatch_search();
        }),
        ("rename", |app| {
            let path = app.conversations[0].path.clone();
            app.finish_list_change(crate::tui::list_change::ListChangeOutcome::Renamed {
                path,
                title: "Renamed".to_owned(),
                result: Ok(crate::history::provider::RenamedTitle::InTranscript),
            });
        }),
        ("delete", |app| {
            let path = app.conversations[0].path.clone();
            app.finish_list_change(crate::tui::list_change::ListChangeOutcome::Deleted {
                title: app.listed_title(&path),
                path,
                result: Ok(crate::history::provider::Deleted::just_the_session()),
                stages: crate::tui::list_change::DeleteStages::default(),
            });
        }),
    ]
}

#[test]
fn semantic_search_the_list_stops_awaiting_is_cancelled() {
    let mut still_running = Vec::new();
    let mut sending_another = Vec::new();
    for (change, make_change) in changes_that_stop_awaiting_the_semantic_search() {
        let (mut app, worker_commands, sent_request) = app_with_sent_semantic_request();

        make_change(&mut app);

        if !sent_request.is_cancelled() {
            still_running.push(change);
        }
        if !sent_searches(drain_semantic_commands(&worker_commands)).is_empty() {
            sending_another.push(change);
        }
    }

    assert_eq!(
        still_running,
        Vec::<&str>::new(),
        "each change cancels the search"
    );
    assert_eq!(
        sending_another,
        Vec::<&str>::new(),
        "no change sends the semantic worker another search"
    );
}

#[test]
fn semantic_prewarm_the_list_stops_awaiting_keeps_running() {
    let mut cancelled = Vec::new();
    for (change, make_change) in changes_that_stop_awaiting_the_semantic_search() {
        let mut app = semantic_app_with_one_session();
        let (_request_tx, worker_commands, _response_tx) =
            connect_semantic_search_channels(&mut app);
        app.prewarm_semantic_cache();
        let Some((_, prewarm)) = sent_searches(drain_semantic_commands(&worker_commands)).pop()
        else {
            panic!("{change}: the app sends the semantic worker a prewarm");
        };
        assert_eq!(
            app.semantic_search.pending_generation, app.semantic_search.prewarm_generation,
            "{change}: the app awaits the prewarm"
        );

        make_change(&mut app);

        if prewarm.is_cancelled() {
            cancelled.push(change);
        }
    }

    assert_eq!(
        cancelled,
        Vec::<&str>::new(),
        "each change leaves the prewarm running"
    );
}

#[test]
fn semantic_query_interrupts_prewarm_and_keeps_activity_until_query_starts() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    let (request_tx, _request_rx) = mpsc::channel();
    let (response_tx, response_rx) = mpsc::channel();
    app.semantic_search.worker_tx = Some(request_tx);
    app.semantic_search.worker_rx = Some(response_rx);
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(9);
    app.semantic_search.prewarm_generation = Some(9);
    app.semantic_search.prewarm_status = Some(SemanticProgress::Embedding {
        completed: 3,
        total: 10,
    });
    let prewarm_request = app.semantic_search.sent_requests.child();
    app.query = "needle".to_string();

    app.dispatch_search();
    let real_generation = app.search_generation();

    assert!(prewarm_request.is_cancelled());
    assert_eq!(app.semantic_search.prewarm_generation, Some(9));
    assert_eq!(
        app.semantic_activity_status_text().as_deref(),
        Some("sem embedding 30%  3/10 chunks")
    );

    send_semantic_progress_response(&response_tx, real_generation, SemanticProgress::Ranking);
    assert!(app.receive_search_results());
    assert_eq!(app.semantic_search.prewarm_generation, None);
    assert_eq!(app.semantic_search.prewarm_status, None);

    send_semantic_complete_response(
        &response_tx,
        real_generation,
        vec![0],
        HashMap::new(),
        SemanticProgress::Complete,
    );

    assert!(app.receive_search_results());
    assert!(!app.has_search_work_in_flight());
    assert_eq!(app.semantic_activity_status_text(), None);
}

#[test]
fn semantic_empty_corpus_status_is_visible_after_completion() {
    let mut app = app_with_semantic_mode(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    let (_request_tx, request_rx, response_tx) = connect_semantic_search_channels(&mut app);
    app.list_search_mode = ListSearchMode::Semantic;
    app.search_generation.advance_to(7);
    app.semantic_search.pending_generation = Some(7);
    drop(request_rx);

    send_semantic_complete_response(
        &response_tx,
        7,
        Vec::new(),
        HashMap::new(),
        SemanticProgress::EmptyCorpus,
    );

    assert!(app.receive_search_results());
    assert_eq!(app.semantic_status_text().as_deref(), Some("sem no text"));
    assert!(app.filtered().is_empty());
    assert_eq!(app.selected(), None);
}

#[test]
fn lexical_toggle_clears_semantic_error_and_pending_status() {
    let mut app = app_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );
    app.list_search_mode = ListSearchMode::Semantic;
    app.query = "needle".to_string();
    app.semantic_search.pending_generation = Some(3);
    app.semantic_search.pending_status = Some(SemanticProgress::Ranking);
    app.semantic_search.error = Some("failed".to_string());

    app.toggle_list_search_mode();

    assert_eq!(app.list_search_mode(), ListSearchMode::Lexical);
    assert_eq!(app.semantic_search.pending_generation, None);
    assert_eq!(app.semantic_search.pending_status, None);
    assert_eq!(app.semantic_search_error(), None);
    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
}

#[test]
fn ctrl_t_toggles_to_lexical_mode_when_semantic_session_active() {
    let mut app = app_with_options(
        vec![],
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
    );

    app.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL, 10);

    assert_eq!(app.list_search_mode(), ListSearchMode::Lexical);
}

#[test]
fn configured_ctrl_t_binding_takes_precedence_over_semantic_toggle() {
    let keys = KeyBindings {
        rename: crate::config::KeyBinding {
            code: KeyCode::Char('t'),
            modifiers: KeyModifiers::CONTROL,
        },
    };
    let mut app = App::new_with_options(
        vec![conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        )],
        ToolDisplayMode::Truncated,
        false,
        keys,
        vec![],
        TuiSearchOptions {
            default_mode: ListSearchMode::Semantic,
        },
        test_environment(Vec::new(), None),
    );

    app.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL, 10);

    assert_eq!(app.list_search_mode(), ListSearchMode::Semantic);
    assert!(matches!(app.dialog_mode, DialogMode::Rename { .. }));
}

#[test]
fn workspace_toggle_dispatches_new_semantic_request() {
    let (mut app, request_rx, _response_tx) =
        app_with_single_visible_conversation_and_semantic_worker();
    app.list_filters.workspace = Some(workspace_at_home(Path::new("/tmp/visible")));
    app.query = "needle".to_string();

    app.toggle_workspace_filter();

    let commands = drain_semantic_commands(&request_rx);
    assert_eq!(last_semantic_scope(&commands).unwrap().2, vec![0]);
    assert_eq!(last_semantic_search(&commands).unwrap().1, "needle");
    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
    assert_eq!(app.selected(), Some(0));
    assert_eq!(app.semantic_search_error(), None);
}

#[test]
fn workspace_toggle_in_semantic_mode_hides_other_workspaces_before_results_arrive() {
    let mut app = app_with_semantic_mode(vec![
        conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        ),
        conversation(
            Some("Other"),
            "-tmp-other",
            "33333333-3333-4333-8333-333333333333",
            "needle",
        ),
    ]);
    let (_request_tx, _request_rx, _response_tx) = connect_semantic_search_channels(&mut app);
    app.list_filters.workspace = Some(workspace_at_home(Path::new("/tmp/visible")));
    app.query = "needle".to_string();
    app.filtered = vec![0, 1];
    app.selected = Some(1);

    app.toggle_workspace_filter();

    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
    assert_eq!(app.selected(), Some(0));
}

#[test]
fn uuid_dispatch_invalidates_stale_search_response() {
    let uuid = "11111111-1111-4111-8111-111111111111";
    let mut app = app(
        vec![
            conversation(Some("Hidden"), "-tmp-hidden", uuid, "needle"),
            conversation(
                Some("Visible"),
                "-tmp-visible",
                "22222222-2222-4222-8222-222222222222",
                "needle",
            ),
        ],
        vec!["Hidden"],
    );

    let (tx, rx) = mpsc::channel();
    app.search_rx = rx;
    app.search_generation.advance_to(1);
    app.search_started_at = Some(app.clock().now());

    app.query = uuid.to_string();
    app.dispatch_search();
    assert_eq!(filtered_projects(&app), vec![Some("Hidden")]);

    tx.send(SearchResponse {
        filtered: vec![1],
        generation: 1,
        mode: ListSearchMode::Lexical,
        evidence: HashMap::new(),
        lines: ResultLines::default(),
        is_exact_literal: false,
    })
    .unwrap();

    app.receive_search_results();
    assert_eq!(filtered_projects(&app), vec![Some("Hidden")]);
}

#[test]
fn finish_loading_invalidates_stale_loading_search_response() {
    let mut app = App::new_loading_with_options(
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        ListFilters::default(),
        TuiSearchOptions::default(),
        test_environment(Vec::new(), None),
    );

    let (tx, rx) = mpsc::channel();
    app.search_rx = rx;
    app.search_generation.advance_to(1);
    app.search_started_at = Some(app.clock().now());

    app.append_conversations(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    app.finish_loading();
    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);

    tx.send(SearchResponse {
        filtered: vec![],
        generation: 1,
        mode: ListSearchMode::Lexical,
        evidence: HashMap::new(),
        lines: ResultLines::default(),
        is_exact_literal: false,
    })
    .unwrap();

    app.receive_search_results();
    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
}

#[test]
fn workspace_filter_without_project_context_keeps_rows() {
    let mut app = App::new_loading_with_options(
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        ListFilters {
            workspace_filter: true,
            ..ListFilters::default()
        },
        TuiSearchOptions::default(),
        test_environment(Vec::new(), None),
    );

    app.append_conversations(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);

    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
}

#[test]
fn exclude_projects_filters_incremental_loading() {
    let mut app = App::new_loading_with_options(
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        ListFilters {
            excluded_projects: ["Hidden".to_string()].into_iter().collect(),
            ..ListFilters::default()
        },
        TuiSearchOptions::default(),
        test_environment(Vec::new(), None),
    );

    app.append_conversations(vec![
        conversation(
            Some("Hidden"),
            "-tmp-hidden",
            "11111111-1111-4111-8111-111111111111",
            "needle",
        ),
        conversation(
            Some("Visible"),
            "-tmp-visible",
            "22222222-2222-4222-8222-222222222222",
            "needle",
        ),
    ]);

    assert_eq!(filtered_projects(&app), vec![Some("Visible")]);
}

/// The session ID and agent of each row `app` shows, top first.
fn shown_rows(app: &App) -> Vec<(String, Source)> {
    app.filtered()
        .iter()
        .map(|&index| {
            let row = &app.conversations()[index];
            (row.session_id.clone(), row.source)
        })
        .collect()
}

/// The rows of `rows` from `agent`, in the same order.
fn rows_of_agent(rows: Vec<(String, Source)>, agent: Source) -> Vec<(String, Source)> {
    rows.into_iter()
        .filter(|(_, source)| *source == agent)
        .collect()
}

/// A loaded list of Claude and Pi sessions, alternating, newest first, each
/// containing `needle`, launched with `agent`.
fn list_of_two_agents(agent: AgentFilter) -> App {
    let mut app = App::new_loading_with_options(
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        ListFilters {
            agent,
            ..ListFilters::default()
        },
        TuiSearchOptions {
            default_mode: ListSearchMode::Lexical,
        },
        test_environment(Vec::new(), None),
    );
    let sources = [Source::Claude, Source::Pi, Source::Claude, Source::Pi];
    let rows = sources
        .into_iter()
        .zip(1u32..)
        .map(|(source, digit)| {
            let id = format!(
                "{}-1111-4111-8111-111111111111",
                digit.to_string().repeat(8)
            );
            let mut row = conversation(Some("project"), "-tmp-project", &id, "needle");
            row.source = source;
            row.timestamp = Local
                .with_ymd_and_hms(2026, 5, 10 - digit, 12, 0, 0)
                .unwrap();
            row
        })
        .collect();
    app.append_conversations(rows);
    app.finish_loading();
    app
}

/// The rows `app` shows for `query`, once its search completes.
fn shown_rows_for_query(app: &mut App, query: &str) -> Vec<(String, Source)> {
    app.query = query.to_string();
    app.update_filter();
    app.settle_search_for_test();
    shown_rows(app)
}

#[test]
fn agent_filter_shows_its_agents_rows_in_unfiltered_order_in_list_and_search() {
    let mut every_agent = list_of_two_agents(AgentFilter::default());
    let mut pi_only = list_of_two_agents(AgentFilter::new(Some(Source::Pi)));

    let unfiltered_list = shown_rows(&every_agent);
    assert_eq!(unfiltered_list.len(), 4);
    assert_eq!(
        shown_rows(&pi_only),
        rows_of_agent(unfiltered_list, Source::Pi)
    );

    let unfiltered_search = shown_rows_for_query(&mut every_agent, "needle");
    assert_eq!(unfiltered_search.len(), 4);
    assert_eq!(
        shown_rows_for_query(&mut pi_only, "needle"),
        rows_of_agent(unfiltered_search, Source::Pi)
    );
}

#[test]
fn session_id_finds_session_agent_filter_hides() {
    let mut pi_only = list_of_two_agents(AgentFilter::new(Some(Source::Pi)));
    let claude_session = pi_only
        .conversations()
        .iter()
        .find(|row| row.source == Source::Claude)
        .map(|row| (row.session_id.clone(), row.source))
        .unwrap();
    assert!(!shown_rows(&pi_only).contains(&claude_session));

    pi_only.query = claude_session.0.clone();
    pi_only.update_filter();

    assert_eq!(shown_rows(&pi_only), [claude_session]);
}

#[test]
fn empty_exclusions_preserve_browse_results() {
    let app = app(
        vec![
            conversation(
                Some("Hidden"),
                "-tmp-hidden",
                "11111111-1111-4111-8111-111111111111",
                "needle",
            ),
            conversation(
                None,
                "-tmp-none",
                "22222222-2222-4222-8222-222222222222",
                "needle",
            ),
        ],
        vec![],
    );

    assert_eq!(filtered_projects(&app), vec![Some("Hidden"), None]);
}

#[test]
fn project_without_name_is_never_excluded() {
    let app = app(
        vec![conversation(
            None,
            "-tmp-none",
            "11111111-1111-4111-8111-111111111111",
            "needle",
        )],
        vec![""],
    );

    assert_eq!(filtered_projects(&app), vec![None]);
}

#[test]
fn single_file_mode_has_no_project_exclusions() {
    let path = PathBuf::from("/tmp/hidden.jsonl");
    let app = App::new_single_file(
        DirectFile {
            typed: path.clone(),
            canonical: path,
        },
        ToolDisplayMode::Truncated,
        false,
        KeyBindings::default(),
        test_environment(Vec::new(), None),
    );

    let row = conversation(
        Some("hidden"),
        "-tmp-hidden",
        "11111111-1111-4111-8111-111111111111",
        "needle",
    );
    assert!(!app.list_filters.excluded_projects.excludes(&row));
    assert!(app.is_single_file_mode());
}

#[test]
fn search_reads_label_counts_loading_or_updating_then_unreadable() {
    let shown = |loading, updating, unreadable| {
        describe_search_reads(
            SessionsWithoutTexts {
                loading,
                unreadable,
            },
            updating,
        )
    };

    assert_eq!(shown(0, 0, 0), "", "every session's texts are held");
    assert_eq!(shown(37, 0, 0), " · 37 sessions loading");
    assert_eq!(shown(0, 0, 1), " · 1 session unreadable");
    assert_eq!(
        shown(37, 0, 1),
        " · 37 sessions loading · 1 session unreadable",
        "the unreadable count follows the loading text"
    );
    assert_eq!(
        shown(1, 0, 2),
        " · 1 session loading · 2 sessions unreadable"
    );
    assert_eq!(
        shown(0, 1, 0),
        " · 1 session updating",
        "a session read again counts as updating"
    );
    assert_eq!(
        shown(0, 2, 1),
        " · 2 sessions updating · 1 session unreadable",
        "the unreadable count follows the updating text"
    );
    assert_eq!(
        shown(3, 2, 0),
        " · 3 sessions loading",
        "while sessions load, the bar counts them alone"
    );
}

#[test]
fn semantic_results_count_sessions_their_search_could_not_read() {
    let mut app = app_with_semantic_mode(vec![conversation(
        Some("Visible"),
        "-tmp-visible",
        "22222222-2222-4222-8222-222222222222",
        "needle",
    )]);
    let (_request_tx, _request_rx, response_tx) = connect_semantic_search_channels(&mut app);
    // The list's search counts as this test sets it, not as its worker does.
    app.texts_held_rx = mpsc::channel().1;
    app.texts_held.sessions_without_texts = SessionsWithoutTexts {
        loading: 1,
        unreadable: 5,
    };
    app.query = "needle".to_string();
    app.dispatch_search();
    let before_results = app.search_reads_label();
    response_tx
        .send(SemanticSearchMessage::Complete(
            crate::tui::semantic_worker::SemanticSearchResponse {
                generation: app.search_generation(),
                filtered: vec![0],
                metadata: HashMap::new(),
                error: None,
                progress: SemanticProgress::Complete,
                prewarm: false,
                without_turns: SessionsWithoutTexts {
                    loading: 0,
                    unreadable: 2,
                },
            },
        ))
        .unwrap();
    app.receive_search_results();

    assert_eq!(
        before_results, " · 1 session loading · 5 sessions unreadable",
        "before the semantic results, the list's search counts its own"
    );
    assert_eq!(
        app.search_reads_label(),
        " · 2 sessions unreadable",
        "the semantic results show their own counts in place of the list's"
    );
}
