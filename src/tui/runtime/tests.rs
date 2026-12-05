//! The TUI's event loop body against a test backend, fed the terminal events
//! a test scripts.

use super::*;
use crate::cache_file::test_support::TemporaryCacheDirectory;
use crate::clock::{Clock, SystemClock, TestClock};
use crate::history::sqlite_cache::DATABASE_FILE_NAME;
use crate::history::sqlite_cache::connection::test_hooks::{self, CommitGate};
use crate::history::sqlite_cache::refresh::RefreshOwnership;
use crate::history::sqlite_cache::refresh::tests::{
    OtherProcessOwner, allow_acquisitions, exclusive_lock, expire_last_commit, fail_acquisitions,
    writer_lock_held,
};
use crate::history::{CacheBase, InteractiveCache, ProcessIdentity};
use crate::tui::SessionAction;
use crate::tui::app::ActionAvailability;
use crate::tui::app::claude_home::{
    ClaudeHome, admitted_cache, another_rearview, held_open_by_another_rearview,
    two_agents_first_fill,
};
use crate::tui::app::delete_tests::codex_sessions_under;
use crate::tui::app::{AppMode, UserAction};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Instant;

/// The longest a test ticks while the load or a refresh runs before it
/// fails: a watchdog for a hang, not a limit on how fast the TUI responds.
const BACKGROUND_WORK_LIMIT: Duration = Duration::from_secs(60);

/// The TUI launched over `home`'s sessions with the test's own session cache:
/// the list, filled by the streaming load.
fn launched_over(home: &ClaudeHome) -> Runtime {
    launched_in(home.environment())
}

/// The TUI launched over the sessions `environment` reads.
fn launched_in(environment: Environment) -> Runtime {
    let app = App::new_loading_with_options(
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        ListFilters::default(),
        TuiSearchOptions::default(),
        environment.clone(),
    );
    Runtime::listing(
        app,
        environment,
        Arc::new(LoadMeter::default()),
        RefreshOptions::default(),
    )
}

fn terminal() -> Terminal<TestBackend> {
    Terminal::new(TestBackend::new(100, 30)).unwrap()
}

/// Tick `runtime` without terminal input until `is_done` holds for its app.
fn tick_until(
    runtime: &mut Runtime,
    terminal: &mut Terminal<TestBackend>,
    is_done: impl Fn(&App) -> bool,
) {
    assert!(
        ticks_reach(runtime, terminal, BACKGROUND_WORK_LIMIT, is_done),
        "the background work finishes"
    );
}

/// True when ticking `runtime` without terminal input reaches a state
/// `is_reached` holds for within `limit`.
fn ticks_reach(
    runtime: &mut Runtime,
    terminal: &mut Terminal<TestBackend>,
    limit: Duration,
    is_reached: impl Fn(&App) -> bool,
) -> bool {
    let started = Instant::now();
    while !is_reached(runtime.app()) {
        if started.elapsed() > limit {
            return false;
        }
        runtime
            .tick(terminal, &mut |wait| {
                std::thread::sleep(wait.min(Duration::from_millis(10)));
                Ok(Vec::new())
            })
            .unwrap();
    }
    true
}

/// One tick whose poll returns `events`.
fn tick_with(
    runtime: &mut Runtime,
    terminal: &mut Terminal<TestBackend>,
    events: Vec<Event>,
) -> Tick {
    let mut events = Some(events);
    runtime
        .tick(terminal, &mut |_| Ok(events.take().unwrap_or_default()))
        .unwrap()
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

fn listed_ids(app: &App) -> Vec<&str> {
    app.filtered()
        .iter()
        .map(|&index| app.conversations()[index].session_id.as_str())
        .collect()
}

/// Every character `terminal` last drew, row after row.
fn shown_text(terminal: &Terminal<TestBackend>) -> String {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

/// True when ticking `runtime` without terminal input draws `text` within
/// `limit`.
fn ticks_show(
    runtime: &mut Runtime,
    terminal: &mut Terminal<TestBackend>,
    limit: Duration,
    text: &str,
) -> bool {
    let started = Instant::now();
    loop {
        runtime
            .tick(terminal, &mut |wait| {
                std::thread::sleep(wait.min(Duration::from_millis(10)));
                Ok(Vec::new())
            })
            .unwrap();
        if shown_text(terminal).contains(text) {
            return true;
        }
        if started.elapsed() > limit {
            return false;
        }
    }
}

#[test]
fn ticks_list_launch_load_and_esc_quits() {
    let home = ClaudeHome::new();
    home.write("b", 10, &["b"]);
    home.write("a", 5, &["a"]);
    let mut runtime = launched_over(&home);
    let mut terminal = terminal();

    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    assert_eq!(listed_ids(runtime.app()), ["b", "a"]);

    let tick = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );
    assert!(matches!(tick, Tick::Exit(Action::Quit)));
}

/// The number of sessions the database in `base` holds.
fn cached_session_count(base: &Path) -> i64 {
    rusqlite::Connection::open(base.join(DATABASE_FILE_NAME))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap()
}

/// Refresh ownership of the cache `base` names, acquired on a thread of its
/// own, as a background thread holds it: the TUI's thread is the drawing
/// thread, and refresh ownership refuses the drawing thread.
fn acquired_elsewhere(base: CacheBase) -> RefreshOwnership {
    std::thread::spawn(move || RefreshOwnership::acquire_for_test(&base).unwrap())
        .join()
        .unwrap()
}

/// Press `Ctrl+R`, then tick until the list refresh it requests has begun
/// and its outcome is applied.
fn refresh_the_list(runtime: &mut Runtime, terminal: &mut Terminal<TestBackend>) {
    tick_with(
        runtime,
        terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    tick_until(runtime, terminal, App::is_refreshing);
    tick_until(runtime, terminal, |app| !app.is_refreshing());
}

#[test]
fn ctrl_r_lists_session_written_after_launch() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let mut runtime = launched_over(&home);
    let mut terminal = terminal();
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    home.write("b", 10, &["b"]);

    refresh_the_list(&mut runtime, &mut terminal);

    assert_eq!(listed_ids(runtime.app()), ["b", "a"]);
}

/// The error `runtime` leaves the TUI with, ticking without terminal input.
fn tick_until_error(runtime: &mut Runtime, terminal: &mut Terminal<TestBackend>) -> AppError {
    let started = Instant::now();
    loop {
        let tick = runtime.tick(terminal, &mut |wait| {
            std::thread::sleep(wait.min(Duration::from_millis(10)));
            Ok(Vec::new())
        });
        match tick {
            Err(error) => return error,
            Ok(_) => assert!(started.elapsed() < BACKGROUND_WORK_LIMIT, "the TUI stops"),
        }
    }
}

/// Finish the command whose TUI over the session cache `base` stopped with
/// `error`, as rearview does: delete the cache database when a write found
/// its drive low on space. Returns the stderr it writes.
fn finish_tui_command(error: AppError, base: &crate::history::CacheBase) -> String {
    let mut report = Vec::new();
    let (failed, written) = crate::finish_command(Err(error), Some(base), &mut report);
    written.unwrap();
    assert!(failed, "rearview exits with failure");
    String::from_utf8(report).unwrap()
}

/// A launch whose cache write finds less than 1 GB free on the cache's drive
/// leaves the TUI with the free space, and its report deletes the cache
/// database.
#[test]
fn launch_whose_cache_write_finds_less_than_gigabyte_free_stops_with_free_space() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = TemporaryCacheDirectory::new();
    let environment = home
        .environment_with_cache(
            cache.path(),
            ProcessIdentity::default(),
            Arc::new(SystemClock::new()),
        )
        .with_free_space(950_000_000);
    let base = environment.cache_base().clone();
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();

    let error = tick_until_error(&mut runtime, &mut terminal);
    drop(runtime);
    let report = finish_tui_command(error, &base);

    assert_eq!(
        report,
        "rearview: not enough disk space for the session cache (0.9 GB free, needs at least 1 GB). \
         The session cache was deleted. Free some space and run rearview again.\n"
    );
    assert!(
        crate::history::sqlite_cache::is_emptied(cache.path()),
        "the cache database's contents are deleted"
    );
}

#[test]
fn launch_after_low_space_deletion_stops_while_drive_doesnt_have_room_for_deleted_cache() {
    let sessions = crate::tui::app::claude_home::CacheOutgrowingDrive::new();
    let first = sessions.environment();
    let first_run = crate::history::load_all_conversations(&first, false, None).map(|_| ());
    crate::finish_command(first_run, Some(first.cache_base()), &mut Vec::new())
        .1
        .unwrap();
    sessions.home.watch().mark();
    let environment = sessions.environment_on(Arc::new(SystemClock::new()));
    let base = environment.cache_base().clone();
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();

    let error = tick_until_error(&mut runtime, &mut terminal);
    drop(runtime);
    let report = finish_tui_command(error, &base);

    assert_eq!(
        report,
        "rearview: not enough disk space to rebuild the session cache (1.0 GB free, needs at \
         least 1.1 GB). Free at least 0.1 GB and run rearview again.\n"
    );
    assert_eq!(
        sessions.home.watch().parses_after_mark(),
        0,
        "the launch doesn't parse any session"
    );
}

/// On a first fill of two agents' sessions, a write of the first agent's
/// load finds the drive low on space, and the launch returns early at the
/// second agent's. Once the TUI stops, the report runs the deletion and
/// prints its outcome: deferred while another rearview holds the database
/// open.
#[test]
fn launch_returning_early_on_drive_low_on_space_reports_deletion_another_rearview_defers() {
    let (environment, cache, _homes) = two_agents_first_fill();
    let environment = environment
        .with_disk_space(Arc::new(
            crate::history::sqlite_cache::DriveRunningOut::after(0, || {}),
        ))
        .with_low_space_wait(Duration::from_millis(300));
    let base = environment.cache_base().clone();
    let another_rearview = held_open_by_another_rearview(cache.path());
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();

    let error = tick_until_error(&mut runtime, &mut terminal);
    drop(runtime);
    let report = finish_tui_command(error, &base);

    assert_eq!(
        report,
        "rearview: not enough disk space for the session cache (0.9 GB free, needs at least 1 GB). \
         The session cache was not deleted: another rearview has it open. Free some space and run \
         rearview again.\n"
    );
    drop(another_rearview);
}

/// The user quits while the launch's first free-space check runs on a drive
/// low on space. The TUI exits without the error; once the free-space
/// check ends, rearview reports the low-space message and deletes the cache
/// database.
#[test]
fn quit_while_launch_finds_drive_low_on_space_reports_low_space_once_check_ends() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = TemporaryCacheDirectory::new();
    let (checking, is_checking) = std::sync::mpsc::channel::<()>();
    let (wait_begins, wait_began) = std::sync::mpsc::channel::<()>();
    // The launch's first free-space check answers only once the exit waits
    // for it: rearview reads the latch too early unless it waits for the
    // check to end. Later checks answer at once.
    let first_check = std::sync::Mutex::new(Some((checking, wait_began)));
    let drive = crate::history::sqlite_cache::DriveRunningOut::after(0, move || {
        if let Some((checking, wait_began)) = first_check.lock().unwrap().take() {
            checking.send(()).unwrap();
            let _ = wait_began.recv_timeout(BACKGROUND_WORK_LIMIT);
        }
    });
    let environment = home
        .environment_with_cache(
            cache.path(),
            ProcessIdentity::default(),
            Arc::new(SystemClock::new()),
        )
        .with_disk_space(Arc::new(drive));
    let base = environment.cache_base().clone();
    base.low_space().on_wait_start(move || {
        let _ = wait_begins.send(());
    });
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();
    is_checking
        .recv_timeout(BACKGROUND_WORK_LIMIT)
        .expect("the launch checks the drive's free space");

    let Tick::Exit(action) = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    ) else {
        panic!("the TUI exits");
    };
    assert!(matches!(action, Action::Quit), "the user quits");
    let exit = runtime.finish(Ok(action));
    let mut report = Vec::new();
    let (failed, written) = crate::finish_command(exit.map(|_| ()), Some(&base), &mut report);

    written.unwrap();
    assert!(failed, "rearview exits with failure");
    assert_eq!(
        String::from_utf8(report).unwrap(),
        "rearview: not enough disk space for the session cache (0.9 GB free, needs at least 1 GB). \
         The session cache was deleted. Free some space and run rearview again.\n"
    );
    assert!(
        crate::history::sqlite_cache::is_emptied(cache.path()),
        "the cache database's contents are deleted"
    );
}

/// A drive with room until `run_out` is called, then 0.9 GB free. The
/// first check on the short drive reports that it is checking on `checking`,
/// then answers once `answer` receives.
struct DriveRunningOutOnCall {
    is_short: AtomicBool,
    first_short_check: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl DriveRunningOutOnCall {
    fn new(checking: mpsc::Sender<()>, answer: mpsc::Receiver<()>) -> Self {
        Self {
            is_short: AtomicBool::new(false),
            first_short_check: Mutex::new(Some((checking, answer))),
        }
    }

    fn run_out(&self) {
        self.is_short.store(true, Ordering::SeqCst);
    }
}

impl crate::free_space::DiskSpace for DriveRunningOutOnCall {
    fn available_bytes(&self, _path: &Path) -> Option<u64> {
        if !self.is_short.load(Ordering::SeqCst) {
            return Some(10 * crate::history::sqlite_cache::FREE_SPACE_FLOOR);
        }
        if let Some((checking, answer)) = self.first_short_check.lock().unwrap().take() {
            checking.send(()).unwrap();
            let _ = answer.recv_timeout(BACKGROUND_WORK_LIMIT);
        }
        Some(900_000_000)
    }
}

/// The user resumes a listed session while a list refresh's cache write is
/// finding the drive low on space. Once the TUI stops, rearview doesn't
/// launch the agent: it reports the low-space message and deletes the cache
/// database.
#[test]
fn resume_while_refresh_finds_drive_low_on_space_reports_low_space_without_launching_agent() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = TemporaryCacheDirectory::new();
    let (checking, is_checking) = mpsc::channel();
    let (answer, answered) = mpsc::channel();
    let drive = Arc::new(DriveRunningOutOnCall::new(checking, answered));
    let environment = home
        .environment_with_cache(
            cache.path(),
            ProcessIdentity::default(),
            Arc::new(SystemClock::new()),
        )
        .with_disk_space(drive.clone());
    let base = environment.cache_base().clone();
    // The check answers only once the exit waits for it.
    base.low_space().on_wait_start(move || {
        let _ = answer.send(());
    });
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    drive.run_out();
    home.write("b", 10, &["b"]);
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    assert!(
        ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |_| {
            is_checking.try_recv().is_ok()
        }),
        "the refresh's cache write checks the drive's free space"
    );

    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('x'), KeyModifiers::CONTROL)],
    );
    let Tick::Exit(action) = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::NONE)],
    ) else {
        panic!("the TUI exits");
    };
    assert!(matches!(action, Action::Resume(_)), "the user resumes");
    let launched = std::cell::Cell::new(false);
    let exit = runtime
        .finish(Ok(action))
        .and_then(|(action, conversations)| {
            crate::act_on_tui_exit(action, conversations, |_, _| {
                launched.set(true);
                Ok(())
            })
        });
    let mut report = Vec::new();
    let (failed, written) = crate::finish_command(exit.map(|_| ()), Some(&base), &mut report);

    written.unwrap();
    assert!(!launched.get(), "rearview doesn't launch the agent");
    assert!(failed, "rearview exits with failure");
    assert_eq!(
        String::from_utf8(report).unwrap(),
        "rearview: not enough disk space for the session cache (0.9 GB free, needs at least 1 GB). \
         The session cache was deleted. Free some space and run rearview again.\n"
    );
    assert!(
        crate::history::sqlite_cache::is_emptied(cache.path()),
        "the cache database's contents are deleted"
    );
}

/// Behind another rearview's rebuild, the launch shows the rebuilding label
/// while it waits.
#[test]
fn launch_behind_another_rearviews_rebuild_shows_wait_while_it_waits() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let rebuild = exclusive_lock(cache.path());
    let mut runtime = launched_in(home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    ));
    let mut terminal = terminal();

    let showed_the_wait = ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "Another rearview is rebuilding the session cache…",
    );
    drop(rebuild);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());

    assert!(
        showed_the_wait,
        "the launch shows that another rearview rebuilds the cache while it waits"
    );
}

/// During another rearview's ordinary refresh, the launch lists the cache
/// as it is under the waiting label, then reads what that refresh left out
/// once it completes.
#[test]
fn launch_behind_another_rearviews_refresh_lists_cache_as_it_is_under_label() {
    let home = ClaudeHome::new();
    home.write("b", 10, &["b"]);
    let a = home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let environment =
        home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock.clone());
    home.rows(&environment);
    home.append(&a, 6, "written after the cache");
    let other_refresh = AnotherRearviewsRefresh::of(cache.path(), clock);
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();

    let listed_the_cache = ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
        listed_ids(app) == ["b", "a"]
    });
    assert!(
        listed_the_cache,
        "the launch lists the cached sessions while another rearview refreshes"
    );
    let shown = shown_text(&terminal);
    let cached_message_count = runtime.app().conversations()[1].message_count;
    drop(other_refresh);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());

    assert!(
        shown.contains("Another rearview is refreshing…"),
        "the launch shows the waiting label: {shown}"
    );
    assert_eq!(cached_message_count, 1);
    assert_eq!(runtime.app().conversations()[1].message_count, 2);
}

/// The refresh owner the session cache database in `base` stores; `None`
/// while no refresh owns the cache.
fn stored_owner(base: &Path) -> Option<String> {
    rusqlite::Connection::open(base.join(DATABASE_FILE_NAME))
        .unwrap()
        .query_row(
            "SELECT owner FROM refresh_state WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// SQLite's exclusive lock on the session cache database in a base, as a
/// connection that closes last holds it through its checkpoint. It is taken
/// when the first connection that can write opens after a new refresh owner
/// acquired the cache, and released when the thread that opened that
/// connection opens another.
struct LockedAtNewOwnersFirstWriter {
    is_taken: Arc<AtomicBool>,
    _installed: test_hooks::Installed,
}

impl LockedAtNewOwnersFirstWriter {
    /// The lock for the next owner of the cache in `base`, after the owner
    /// stored now.
    fn on(base: &Path) -> Self {
        let directory = base.to_path_buf();
        let owner_before = stored_owner(base);
        let is_taken = Arc::new(AtomicBool::new(false));
        let taken = Arc::clone(&is_taken);
        let held: Mutex<Option<(std::thread::ThreadId, rusqlite::Connection)>> = Mutex::new(None);
        let installed = test_hooks::on_every_connection(base, move |connection| {
            let mut held = held.lock().unwrap();
            if let Some((thread, _)) = &*held {
                if *thread == std::thread::current().id() {
                    *held = None;
                }
                return;
            }
            if taken.load(Ordering::SeqCst)
                || connection.is_readonly(rusqlite::MAIN_DB).unwrap()
                || stored_owner(&directory).is_none_or(|owner| Some(owner) == owner_before)
            {
                return;
            }
            taken.store(true, Ordering::SeqCst);
            *held = Some((std::thread::current().id(), exclusive_lock(&directory)));
        });
        Self {
            is_taken,
            _installed: installed,
        }
    }

    fn is_taken(&self) -> bool {
        self.is_taken.load(Ordering::SeqCst)
    }
}

/// Behind another rearview's refresh, the launch lists the cached sessions,
/// then refreshes them once that refresh ends, when another connection
/// holds the database's exclusive lock as the launch opens its first write
/// batch.
#[test]
fn launch_behind_another_refresh_waits_out_locked_database_and_refreshes() {
    let home = ClaudeHome::new();
    home.write("b", 10, &["b"]);
    let a = home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let environment =
        home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock.clone());
    home.rows(&environment);
    home.append(&a, 6, "written after the cache");
    let other_refresh = AnotherRearviewsRefresh::of(cache.path(), clock);
    let locked = LockedAtNewOwnersFirstWriter::on(cache.path());
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();

    let listed_the_cache = ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
        listed_ids(app) == ["b", "a"]
    });
    drop(other_refresh);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());

    assert!(
        listed_the_cache,
        "the launch lists the cached sessions while another rearview refreshes"
    );
    assert!(
        locked.is_taken(),
        "the launch's refresh opens a connection that can write"
    );
    assert_eq!(
        runtime.app().conversations()[1].message_count,
        2,
        "the launch refreshes the changed session once the database is unlocked"
    );
}

/// Behind another rearview's refresh whose write outlasts the lock wait, the
/// launch keeps waiting, then caches the session it lists. It doesn't parse
/// the transcripts itself while the other rearview writes.
#[test]
fn launch_behind_another_rearviews_long_write_waits_for_it_instead_of_reading_transcripts() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let clock: Arc<dyn Clock> = Arc::new(TestClock::default());
    let other_refresh =
        RefreshOwnership::acquire_for_test(&another_rearview(cache.path(), clock.clone())).unwrap();
    let write_batch = writer_lock_held(cache.path());
    let mut runtime =
        launched_in(home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock));
    let mut terminal = terminal();

    let finished_during_the_write =
        ticks_reach(&mut runtime, &mut terminal, Duration::from_secs(1), |app| {
            !app.is_loading()
        });
    drop(write_batch);
    drop(other_refresh);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());

    assert!(
        !finished_during_the_write,
        "the launch doesn't read the transcripts itself while another rearview writes"
    );
    assert_eq!(
        cached_session_count(cache.path()),
        1,
        "the launch caches the session it lists"
    );
}

/// The message count of the copy of the session the database in `base`
/// holds.
fn cached_message_count(base: &Path) -> i64 {
    rusqlite::Connection::open(base.join(DATABASE_FILE_NAME))
        .unwrap()
        .query_row("SELECT message_count FROM sessions", [], |row| row.get(0))
        .unwrap()
}

/// A list `Ctrl+R` pressed during the launch is queued, and runs once the
/// launch finishes.
#[test]
fn ctrl_r_pressed_during_launch_runs_after_it() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let rebuild = exclusive_lock(cache.path());
    let mut runtime = launched_in(home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    ));
    let mut terminal = terminal();
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    assert!(runtime.app().is_loading());

    drop(rebuild);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());

    assert!(
        runtime.app().is_refreshing(),
        "the Ctrl+R pressed during the launch starts a refresh"
    );
    tick_until(&mut runtime, &mut terminal, |app| !app.is_refreshing());
}

/// A list `Ctrl+R` waiting for another rearview's refresh when the TUI quits
/// doesn't take ownership once that refresh ends.
#[test]
fn list_refresh_waiting_at_quit_doesnt_refresh_once_other_rearview_finishes() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut runtime = launched_in(home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        clock.clone(),
    ));
    let mut terminal = terminal();
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    let other_refresh = AnotherRearviewsRefresh::of(cache.path(), clock.clone());
    home.append(&a, 6, "written after the launch");
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    assert!(ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "Another rearview is refreshing…"
    ));
    let tick = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );
    assert!(matches!(tick, Tick::Exit(Action::Quit)));

    drop(other_refresh);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_refreshing());

    assert_eq!(
        cached_message_count(cache.path()),
        1,
        "the refresh doesn't run after the TUI quits"
    );
    assert_eq!(
        InteractiveCache::at(another_rearview(cache.path(), clock)).awaited_refresh(),
        None
    );
}

/// Quitting releases this process's refresh ownership in the database;
/// otherwise other rearviews wait up to 15 seconds to take it over.
#[test]
fn quitting_releases_refresh_ownership_this_process_holds() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let clock: Arc<dyn Clock> = Arc::new(TestClock::default());
    let environment =
        home.environment_with_cache(cache.path(), ProcessIdentity::default(), clock.clone());
    let cache_base = environment.cache_base().clone();
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    let held_by_a_background_thread = acquired_elsewhere(cache_base);

    let tick = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );

    assert!(matches!(tick, Tick::Exit(Action::Quit)));
    assert_eq!(
        InteractiveCache::at(another_rearview(cache.path(), clock)).awaited_refresh(),
        None,
        "another rearview doesn't find this process's refresh running"
    );
    assert!(!held_by_a_background_thread.token().can_publish());
}

/// Quitting while the launch parses a root stops the launch before its next
/// root, and leaves the cache to another rearview once the parse it held
/// ends.
#[test]
fn quitting_during_launch_stops_it_before_its_next_parse() {
    let cache = admitted_cache();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut terminal = terminal();
    let (mut runtime, watch, _roots) =
        launched_with_first_parse_held(cache.path(), clock.clone(), &mut terminal);

    let tick = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );
    watch.mark();
    watch.release();

    assert!(matches!(tick, Tick::Exit(Action::Quit)));
    wait_until_another_rearview_acquires(cache.path(), clock);
    assert_eq!(
        watch.parses_after_mark(),
        0,
        "the launch doesn't parse the next root after the TUI quits"
    );
}

#[test]
fn quitting_during_parse_returns_without_waiting_for_it() {
    let cache = admitted_cache();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut terminal = terminal();
    let (mut runtime, watch, _roots) =
        launched_with_first_parse_held(cache.path(), clock.clone(), &mut terminal);
    // Release the parse once the quit returns, or after
    // `BACKGROUND_WORK_LIMIT` should the quit wait for the parse. The
    // releasing thread returns true when the quit returned first.
    let (quit_returned, has_quit_returned) = mpsc::channel::<()>();
    let releaser = watch.clone();
    let release = std::thread::spawn(move || {
        let returned_first = has_quit_returned
            .recv_timeout(BACKGROUND_WORK_LIMIT)
            .is_ok();
        releaser.release();
        returned_first
    });

    let busy_waits = test_hooks::BusyWaits::record_on_this_thread();
    let tick = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );
    drop(runtime);
    let waits = busy_waits.take();
    let _ = quit_returned.send(());
    let quit_returned_during_the_parse = release.join().unwrap();

    assert!(matches!(tick, Tick::Exit(Action::Quit)));
    assert!(
        quit_returned_during_the_parse,
        "the quit returns while the parse runs"
    );
    assert!(
        waits.iter().all(Duration::is_zero),
        "the quit doesn't wait for SQLite's locks: {waits:?}"
    );
    wait_until_another_rearview_acquires(cache.path(), clock);
}

/// Launches the TUI over two Claude Code roots with the session cache in
/// `cache`, and ticks it on `terminal` until the launch's first parse
/// begins. Returns the runtime, the watch holding that parse, and the roots.
fn launched_with_first_parse_held(
    cache: &Path,
    clock: Arc<dyn Clock>,
    terminal: &mut Terminal<TestBackend>,
) -> (
    Runtime,
    crate::history::provider::ParseWatch,
    [ClaudeHome; 2],
) {
    let (first_root, second_root) = (ClaudeHome::new(), ClaudeHome::new());
    first_root.write("0f000000-0000-4000-8000-000000000001", 5, &["first root"]);
    second_root.write("0f000000-0000-4000-8000-000000000002", 6, &["second root"]);
    second_root.write("0f000000-0000-4000-8000-000000000003", 7, &["second root"]);
    let watch = crate::history::provider::ParseWatch::default();
    let storage: &'static dyn crate::history::provider::SessionStorage =
        Box::leak(Box::new(crate::history::provider::WatchedStorage {
            inner: crate::history::Source::Claude.provider().storage(),
            roots: [&first_root, &second_root]
                .map(|home| {
                    crate::history::provider::SessionRoot::new(home.project().parent().unwrap())
                })
                .to_vec(),
            watch: watch.clone(),
        }));
    let mut runtime = launched_in(Environment::new(
        vec![storage],
        cache.to_path_buf(),
        ProcessIdentity::default(),
        clock,
        Arc::new(crate::history::provider::walk::SystemLister),
    ));
    watch.hold();
    let deadline = Instant::now() + BACKGROUND_WORK_LIMIT;
    while watch.parses_begun() == 0 {
        assert!(Instant::now() < deadline, "the launch begins parsing");
        tick_with(&mut runtime, terminal, Vec::new());
    }
    (runtime, watch, [first_root, second_root])
}

/// The supervisor's drop, as at an exit after its exit tick, tries to release
/// an idle ownership once while another connection holds SQLite's writer
/// lock.
#[test]
fn supervisor_drop_tries_each_release_once_while_writer_lock_is_held() {
    let home = ClaudeHome::new();
    let cache = admitted_cache();
    let environment = home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::new(SystemClock::new()),
    );
    let owner = RefreshOwnership::acquire_for_test(environment.cache_base()).unwrap();
    let supervisor = TaskSupervisor::start(environment, Arc::default());
    let writer = writer_lock_held(cache.path());

    let busy_waits = test_hooks::BusyWaits::record_on_this_thread();
    drop(supervisor);
    let waits = busy_waits.take();
    drop(writer);
    drop(owner);

    assert_eq!(
        waits,
        [Duration::ZERO],
        "the drop tries the release once, without waiting for the writer lock"
    );
}

/// Wait until another rearview acquires refresh ownership of the cache in
/// `cache`: the quit TUI's launch releases it once its held parse ends.
fn wait_until_another_rearview_acquires(cache: &Path, clock: Arc<dyn Clock>) {
    let other = another_rearview(cache, clock);
    let deadline = Instant::now() + BACKGROUND_WORK_LIMIT;
    while !matches!(
        RefreshOwnership::try_acquire_now(&other).unwrap(),
        crate::history::sqlite_cache::refresh::Acquisition::Acquired(_)
    ) {
        assert!(
            Instant::now() < deadline,
            "the launch releases the cache after the TUI quits"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// While this rearview's own launch rebuilds an outdated cache, a session
/// found by ID waits for this rearview, not for another.
#[test]
fn id_lookup_during_this_rearviews_own_rebuild_doesnt_name_another_rearview() {
    const LATER: &str = "0f000000-0000-4000-8000-0000000000aa";
    let home = ClaudeHome::new();
    let a = home.write("0f000000-0000-4000-8000-000000000001", 5, &["first"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    home.append(&a, 6, "written after the launch");
    home.write(LATER, 10, &["written later"]);
    rusqlite::Connection::open(cache.path().join(DATABASE_FILE_NAME))
        .unwrap()
        .execute(
            "UPDATE meta SET value = '0' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    let rebuild = test_hooks::RebuildGate::closed_on(cache.path());
    open_the_selected_session(&mut runtime, &mut terminal);
    let deadline = Instant::now() + BACKGROUND_WORK_LIMIT;
    while !rebuild.is_rebuild_held() {
        assert!(
            Instant::now() < deadline,
            "the session refresh begins a rebuild"
        );
        tick_with(&mut runtime, &mut terminal, Vec::new());
    }
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );

    tick_with(
        &mut runtime,
        &mut terminal,
        LATER
            .chars()
            .map(|character| key(KeyCode::Char(character), KeyModifiers::NONE))
            .collect(),
    );

    assert!(
        !ticks_show(
            &mut runtime,
            &mut terminal,
            Duration::from_secs(1),
            "Another rearview is rebuilding"
        ),
        "the viewer doesn't name this rearview's own rebuild as another rearview's"
    );
    drop(rebuild);
}

/// A list `Ctrl+R` pressed while a session refresh waits for another
/// rearview's refresh runs once that refresh ends, and lists the new session.
#[test]
fn ctrl_r_pressed_while_session_caches_in_background_runs_after_it() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut runtime = launched_in(home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        clock.clone(),
    ));
    let mut terminal = terminal();
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    home.append(&a, 6, "written after the launch");
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Enter, KeyModifiers::NONE)],
    );
    // Take the other rearview's ownership before the refresh the open's read
    // asks for begins: it begins on the next pass, during the open's render.
    assert!(
        ticks_reach(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            App::is_session_refresh_requested
        ),
        "the open's read asks for a session refresh"
    );
    let other_refresh = AnotherRearviewsRefresh::of(cache.path(), clock);
    tick_until(&mut runtime, &mut terminal, |app| {
        matches!(app.app_mode(), AppMode::View(_))
    });
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );
    home.write("b", 10, &["b"]);
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );

    drop(other_refresh);
    let listed_the_new_session =
        ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
            listed_ids(app).contains(&"b")
        });

    assert!(
        listed_the_new_session,
        "the Ctrl+R pressed while the session was being cached lists the new session"
    );
}

/// A list `Ctrl+R` whose cache writes fail keeps each row's cached copy
/// without a pending refresh; the user's next `Ctrl+R` lists the newest
/// messages once writes succeed again.
#[test]
fn list_refresh_whose_cache_write_fails_keeps_cached_copy_until_user_refreshes_again() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let mut runtime = launched_in(home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    ));
    let mut terminal = terminal();
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    home.append(&a, 6, "written after the launch");
    let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let every_commit_after_the_first_fails =
        test_hooks::on_every_connection(cache.path(), move |connection| {
            let commits = Arc::clone(&commits);
            connection
                .commit_hook(Some(move || {
                    commits.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
                }))
                .unwrap();
        });

    refresh_the_list(&mut runtime, &mut terminal);

    let app = runtime.app();
    assert_eq!(
        app.conversations()[0].message_count,
        1,
        "the row is the cached copy"
    );
    assert!(
        !app.is_session_refresh_requested() && !app.is_awaiting_refresh(),
        "the row whose write failed doesn't have a pending refresh"
    );
    drop(every_commit_after_the_first_fails);
    refresh_the_list(&mut runtime, &mut terminal);
    assert_eq!(
        runtime.app().conversations()[0].message_count,
        2,
        "the user's next refresh lists the newest message"
    );
}

/// The TUI launched over `home`'s sessions with the session cache under
/// `cache`, on the system clock, once its launch finished.
fn launched_over_cache(
    home: &ClaudeHome,
    cache: &Path,
    terminal: &mut Terminal<TestBackend>,
) -> Runtime {
    let mut runtime = launched_in(home.environment_with_cache(
        cache,
        ProcessIdentity::default(),
        Arc::new(SystemClock::new()),
    ));
    tick_until(&mut runtime, terminal, |app| !app.is_loading());
    runtime
}

/// Another rearview's refresh of a cache, inside a write batch until the
/// batch ends, and owning the cache until dropped. A waiter for refresh
/// ownership doesn't take over a refresh inside a write batch; it takes over
/// an idle one once the takeover window passes, which a slow run reaches on
/// the system clock and a waiter's polls reach on a test clock within a
/// fraction of a second. The batch doesn't change the launch's first
/// observation, which still judges the commit's age on the launch's clock.
struct AnotherRearviewsRefresh {
    /// Declared before the ownership, so the batch ends first.
    batch: Option<rusqlite::Connection>,
    _ownership: RefreshOwnership,
    clock: Arc<dyn Clock>,
}

impl AnotherRearviewsRefresh {
    /// Another rearview's refresh of the cache in `cache`, on `clock`.
    fn of(cache: &Path, clock: Arc<dyn Clock>) -> Self {
        let ownership = acquired_elsewhere(another_rearview(cache, Arc::clone(&clock)));
        Self {
            batch: Some(writer_lock_held(cache)),
            _ownership: ownership,
            clock,
        }
    }

    /// Commit the write batch with its time, as a refresh's batch commits.
    /// The refresh owns the cache, idle, until dropped.
    fn end_batch(&mut self) {
        let batch = self.batch.take().expect("the batch hasn't ended");
        batch
            .execute(
                "UPDATE refresh_state SET last_commit_ms = ?1",
                [self.clock.wall().timestamp_millis()],
            )
            .unwrap();
        batch.execute_batch("COMMIT").unwrap();
    }
}

/// Another rearview's refresh of `cache` on the system clock, until dropped.
fn another_rearviews_refresh(cache: &Path) -> AnotherRearviewsRefresh {
    AnotherRearviewsRefresh::of(cache, Arc::new(SystemClock::new()))
}

/// Open the selected session in the viewer.
fn open_the_selected_session(runtime: &mut Runtime, terminal: &mut Terminal<TestBackend>) {
    tick_with(
        runtime,
        terminal,
        vec![key(KeyCode::Enter, KeyModifiers::NONE)],
    );
    tick_until(runtime, terminal, |app| {
        matches!(app.app_mode(), AppMode::View(_))
    });
}

/// Delete every session `cache`'s database holds, as a cache that never
/// held them would read.
fn forget_every_cached_session(cache: &Path) {
    rusqlite::Connection::open(cache.join(DATABASE_FILE_NAME))
        .unwrap()
        .execute("DELETE FROM sessions", [])
        .unwrap();
}

/// A hold that keeps a job of this rearview from finishing while a test
/// looks at the screen. Dropping it lets the job finish.
enum Hold {
    /// No other rearview runs; this rearview's own commit waits at a gate.
    ThisRearviewsCommit { _gate: CommitGate },
    /// Another rearview's refresh owns the cache.
    AnotherRearviewsRefresh {
        _refresh: Box<AnotherRearviewsRefresh>,
    },
}

impl Hold {
    fn this_rearviews_commit(cache: &Path) -> Self {
        Self::ThisRearviewsCommit {
            _gate: CommitGate::closed_on(cache),
        }
    }

    fn another_rearviews_refresh(cache: &Path) -> Self {
        Self::AnotherRearviewsRefresh {
            _refresh: Box::new(another_rearviews_refresh(cache)),
        }
    }

    /// True once this hold keeps `app`'s job from finishing: the job runs
    /// toward this rearview's gated commit, or publishes its wait for
    /// another rearview's refresh.
    fn is_holding(&self, app: &App) -> bool {
        match self {
            Self::ThisRearviewsCommit { .. } => app.is_refreshing(),
            Self::AnotherRearviewsRefresh { .. } => app.is_waiting_for_another_rearview(),
        }
    }
}

/// The label the viewer shows over a cached copy while `hold` keeps the
/// session's refresh from finishing: in the status bar's mode cell, or in
/// place of the bar.
fn updating_label(hold: &Hold) -> &'static str {
    match hold {
        Hold::ThisRearviewsCommit { .. } => "updating",
        Hold::AnotherRearviewsRefresh { .. } => "Another rearview is refreshing…",
    }
}

/// Open a session whose transcript changed since it was cached while `hold`
/// keeps its refresh from finishing: the viewer shows the cached copy under
/// `label`, then the newest messages once the refresh finishes.
fn assert_an_opened_changed_session_shows_its_copy_under(
    hold: impl FnOnce(&Path) -> Hold,
    label: impl Fn(&Hold) -> &'static str,
) {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    home.append(&a, 6, "newest question");
    let hold = hold(cache.path());

    open_the_selected_session(&mut runtime, &mut terminal);

    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            label(&hold)
        ),
        "the viewer shows {}",
        label(&hold)
    );
    let shown = shown_text(&terminal);
    assert!(
        shown.contains("first question"),
        "the viewer shows the cached copy: {shown}"
    );
    assert!(
        !shown.contains("newest question"),
        "the drawing thread doesn't read the transcript"
    );
    drop(hold);
    assert!(ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "newest question"
    ));
}

/// Opening a session whose transcript changed since it was cached shows the
/// cached copy with `updating` in the status bar, then the newest messages
/// once its refresh finishes.
#[test]
fn opening_changed_session_shows_cached_copy_under_updating_until_its_refresh_lands() {
    assert_an_opened_changed_session_shows_its_copy_under(
        Hold::this_rearviews_commit,
        updating_label,
    );
}

/// Behind another rearview's refresh, the cached copy shows under that
/// rearview's label, and the newest messages once that refresh finishes.
#[test]
fn opening_changed_session_behind_another_rearviews_refresh_shows_copy_under_its_label() {
    assert_an_opened_changed_session_shows_its_copy_under(
        Hold::another_rearviews_refresh,
        updating_label,
    );
}

/// Open a session not in the session cache while `hold` keeps its refresh
/// from finishing: the viewer shows `label` without any message, then the
/// session once the refresh finishes.
fn assert_an_opened_uncached_session_shows(hold: impl FnOnce(&Path) -> Hold, label: &'static str) {
    let home = ClaudeHome::new();
    home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    forget_every_cached_session(cache.path());
    let hold = hold(cache.path());

    open_the_selected_session(&mut runtime, &mut terminal);

    assert!(
        ticks_show(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, label),
        "the viewer shows {label}"
    );
    assert!(
        !shown_text(&terminal).contains("first question"),
        "the drawing thread doesn't read the transcript"
    );
    drop(hold);
    assert!(ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "first question"
    ));
}

/// A session waiting for another rearview that died during its refresh is
/// refreshed once that rearview's last commit is older than the takeover
/// window.
#[test]
fn opening_changed_session_after_another_rearview_died_mid_refresh_shows_its_newest_messages() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    home.append(&a, 6, "newest question");
    drop(OtherProcessOwner::hold(cache.path()));
    expire_last_commit(cache.path());

    open_the_selected_session(&mut runtime, &mut terminal);

    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "newest question"
        ),
        "the viewer stops waiting for the rearview that died"
    );
}

/// Fail every commit that changes a session in the cache in `base` until
/// the result drops, as a failing disk or a rebuild that cannot start does.
fn fail_session_writes(base: &Path) -> test_hooks::Installed {
    fail_and_count_session_commits(base, &Arc::default())
}

/// Typing text only the transcript holds, since the session was cached,
/// doesn't match any row, because the search worker reads the cached copy.
#[test]
fn search_for_text_newer_than_cached_copy_doesnt_match_session() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    home.append(&a, 6, "zebracorn");

    tick_with(
        &mut runtime,
        &mut terminal,
        "zebracorn"
            .chars()
            .map(|character| key(KeyCode::Char(character), KeyModifiers::NONE))
            .collect(),
    );
    let search_ended = ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
        !app.has_search_work_in_flight()
    });

    assert!(search_ended, "the search ends");
    assert!(
        listed_ids(runtime.app()).is_empty(),
        "the search doesn't match text missing from the cached copy"
    );
}

/// A list refresh whose writes fail is this rearview's own: the list doesn't
/// name another rearview.
#[test]
fn list_refresh_whose_writes_fail_doesnt_report_another_rearview() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    home.append(&a, 6, "newest question");
    let _failing = fail_session_writes(cache.path());

    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );

    assert!(
        !ticks_show(
            &mut runtime,
            &mut terminal,
            Duration::from_secs(3),
            "Another rearview is refreshing"
        ),
        "this rearview's failed refresh isn't reported as another rearview's"
    );
}

/// A viewer `Ctrl+R` whose writes fail ends `updating` over the copy; the
/// newest messages show once writes succeed again and the user refreshes.
#[test]
fn viewer_refresh_whose_writes_fail_shows_newest_messages_once_user_refreshes_again() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    open_the_selected_session(&mut runtime, &mut terminal);
    home.append(&a, 6, "newest question");
    let failing = fail_session_writes(cache.path());
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );

    assert!(
        ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
            !app.is_open_session_updating()
        }),
        "the viewer stops updating after the failed refresh"
    );
    drop(failing);
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "newest question"
        ),
        "the newest messages show after writes succeed again and the user refreshes"
    );
}

/// The text the export in
/// [`export_after_transcript_grew_waits_for_newest_messages`] put
/// on the clipboard.
static EXPORTED_AFTER_GROWTH: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// An export asked for after the open session's transcript grew, without a
/// refresh pending, waits for the session's refresh, so that it holds the
/// newest messages.
#[test]
fn export_after_transcript_grew_waits_for_newest_messages() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    runtime.app_mut().set_clipboard_writer_for_test(|text| {
        *EXPORTED_AFTER_GROWTH.lock().unwrap() = text.to_owned();
        Ok(crate::tui::export::ClipboardDestination::System)
    });
    open_the_selected_session(&mut runtime, &mut terminal);
    home.append(&a, 6, "newest question");

    tick_with(
        &mut runtime,
        &mut terminal,
        vec![
            key(KeyCode::Char('y'), KeyModifiers::NONE),
            key(KeyCode::Char('2'), KeyModifiers::NONE),
        ],
    );
    tick_until(&mut runtime, &mut terminal, |_| {
        !EXPORTED_AFTER_GROWTH.lock().unwrap().is_empty()
    });

    assert!(
        EXPORTED_AFTER_GROWTH
            .lock()
            .unwrap()
            .contains("newest question"),
        "the export doesn't copy the stale copy"
    );
}

/// The TUI showing the file at `path` opened directly, typed as the cache
/// finds it, in `environment`.
fn opened_directly(path: &Path, environment: Environment) -> Runtime {
    let app = App::new_single_file(
        DirectFile {
            typed: path.to_path_buf(),
            canonical: path.to_path_buf(),
        },
        ToolDisplayMode::Hidden,
        false,
        KeyBindings::default(),
        environment.clone(),
    );
    Runtime::single_file(app, environment)
}

/// A session its agent stores, opened directly while it is not in the
/// session cache, shows `Loading…` until its session refresh caches it, then its messages;
/// `Ctrl+R` shows the newest messages.
#[test]
fn stored_session_opened_directly_shows_loading_then_its_messages_from_cache() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let gate = CommitGate::closed_on(cache.path());
    let mut terminal = terminal();
    let mut runtime = opened_directly(
        &a,
        home.environment_with_cache(
            cache.path(),
            ProcessIdentity::default(),
            Arc::new(SystemClock::new()),
        ),
    );

    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "Loading…"
        ),
        "the file opened directly shows Loading…"
    );
    assert!(
        !shown_text(&terminal).contains("first question"),
        "the drawing thread doesn't read the transcript"
    );
    drop(gate);
    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "first question"
        ),
        "the file opened directly shows its messages"
    );
    assert_eq!(
        cached_session_count(cache.path()),
        1,
        "the cache holds the session opened directly"
    );
    home.append(&a, 6, "newest question");
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "newest question"
        ),
        "Ctrl+R shows the newest message"
    );
}

/// A file outside every provider's roots, opened directly, shows its
/// messages once the background worker reads it, and stays out of the cache.
#[test]
fn file_outside_every_root_opened_directly_shows_its_messages_without_caching_them() {
    let home = ClaudeHome::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let copy = elsewhere.path().join("copy.jsonl");
    std::fs::copy(home.write("a", 5, &["first question"]), &copy).unwrap();
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = opened_directly(
        &copy,
        home.environment_with_cache(
            cache.path(),
            ProcessIdentity::default(),
            Arc::new(SystemClock::new()),
        ),
    );

    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "first question"
        ),
        "the file opened directly shows its messages"
    );
    assert_eq!(
        cached_session_count(cache.path()),
        0,
        "a file outside every root isn't cached"
    );
}

/// Opening a session not in the session cache shows `Loading…` until its
/// refresh finishes.
#[test]
fn opening_session_missing_from_cache_shows_loading_until_its_refresh_lands() {
    assert_an_opened_uncached_session_shows(Hold::this_rearviews_commit, "Loading…");
}

/// Behind another rearview's refresh, a session not in the session cache
/// shows that rearview's label until that refresh finishes.
#[test]
fn opening_session_missing_from_cache_behind_another_rearviews_refresh_shows_its_label() {
    assert_an_opened_uncached_session_shows(
        Hold::another_rearviews_refresh,
        "Another rearview is refreshing…",
    );
}

/// `Ctrl+R` in the viewer while `hold` keeps the session's refresh from
/// finishing: the copy on screen stays under the label, then the newest
/// messages show once the refresh finishes.
fn assert_ctrl_r_in_the_viewer_shows_the_newest_messages(hold: impl FnOnce(&Path) -> Hold) {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    open_the_selected_session(&mut runtime, &mut terminal);
    home.append(&a, 6, "newest question");
    let hold = hold(cache.path());

    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );

    let label = updating_label(&hold);
    assert!(
        ticks_show(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, label),
        "the viewer shows {label}"
    );
    assert!(
        !shown_text(&terminal).contains("newest question"),
        "the drawing thread doesn't read the transcript"
    );
    drop(hold);
    assert!(ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "newest question"
    ));
}

/// `Ctrl+R` in the viewer requests the session's refresh: the copy on screen
/// stays under `updating`, then the newest messages show once it finishes.
#[test]
fn ctrl_r_in_viewer_shows_newest_messages_once_sessions_refresh_lands() {
    assert_ctrl_r_in_the_viewer_shows_the_newest_messages(Hold::this_rearviews_commit);
}

/// Behind another rearview's refresh, the copy stays under that rearview's
/// label until that refresh finishes.
#[test]
fn ctrl_r_in_viewer_behind_another_rearviews_refresh_shows_its_label_then_newest_messages() {
    assert_ctrl_r_in_the_viewer_shows_the_newest_messages(Hold::another_rearviews_refresh);
}

/// A copy asked for while `hold` keeps the open session's refresh from
/// finishing waits for the refresh, so it holds the newest messages. `copied`
/// is the test's own clipboard.
fn assert_a_copy_while_updating_holds_the_newest_messages(
    hold: impl FnOnce(&Path) -> Hold,
    copied: &'static std::sync::Mutex<String>,
    writer: fn(&str) -> std::result::Result<crate::tui::export::ClipboardDestination, String>,
) {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    runtime.app_mut().set_clipboard_writer_for_test(writer);
    home.append(&a, 6, "newest question");
    let hold = hold(cache.path());
    open_the_selected_session(&mut runtime, &mut terminal);

    tick_with(
        &mut runtime,
        &mut terminal,
        vec![
            key(KeyCode::Char('y'), KeyModifiers::NONE),
            key(KeyCode::Char('2'), KeyModifiers::NONE),
        ],
    );

    assert!(
        copied.lock().unwrap().is_empty(),
        "the copy waits for the session's refresh"
    );
    drop(hold);
    tick_until(&mut runtime, &mut terminal, |_| {
        !copied.lock().unwrap().is_empty()
    });
    assert!(
        copied.lock().unwrap().contains("newest question"),
        "the copy holds the newest message"
    );
}

/// The text the copy in [`copy_asked_for_while_session_updates_holds_its_newest_messages`]
/// put on the clipboard.
static COPIED_WHILE_UPDATING: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The text the copy in
/// [`copy_asked_for_behind_another_rearviews_refresh_holds_its_newest_messages`]
/// put on the clipboard.
static COPIED_BEHIND_ANOTHER_REARVIEW: std::sync::Mutex<String> =
    std::sync::Mutex::new(String::new());

/// A copy asked for while the open session updates waits for its refresh,
/// so it holds the newest messages.
#[test]
fn copy_asked_for_while_session_updates_holds_its_newest_messages() {
    assert_a_copy_while_updating_holds_the_newest_messages(
        Hold::this_rearviews_commit,
        &COPIED_WHILE_UPDATING,
        |text| {
            *COPIED_WHILE_UPDATING.lock().unwrap() = text.to_owned();
            Ok(crate::tui::export::ClipboardDestination::System)
        },
    );
}

/// Behind another rearview's refresh, the copy waits for that refresh too.
#[test]
fn copy_asked_for_behind_another_rearviews_refresh_holds_its_newest_messages() {
    assert_a_copy_while_updating_holds_the_newest_messages(
        Hold::another_rearviews_refresh,
        &COPIED_BEHIND_ANOTHER_REARVIEW,
        |text| {
            *COPIED_BEHIND_ANOTHER_REARVIEW.lock().unwrap() = text.to_owned();
            Ok(crate::tui::export::ClipboardDestination::System)
        },
    );
}

/// Type the ID of a session written after the launch while `hold` keeps its
/// refresh from finishing: the list shows `Loading…`, then lists the session
/// once the refresh finishes.
fn assert_an_id_lookup_lists_the_session_once_its_refresh_lands(hold: impl FnOnce(&Path) -> Hold) {
    const LATER: &str = "0f000000-0000-4000-8000-0000000000aa";
    let home = ClaudeHome::new();
    home.write("0f000000-0000-4000-8000-000000000001", 5, &["first"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    home.write(LATER, 10, &["written after the launch"]);
    let hold = hold(cache.path());

    tick_with(
        &mut runtime,
        &mut terminal,
        LATER
            .chars()
            .map(|character| key(KeyCode::Char(character), KeyModifiers::NONE))
            .collect(),
    );

    assert!(ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "Loading…"
    ));
    assert!(
        !listed_ids(runtime.app()).contains(&LATER),
        "the session isn't listed before its refresh finishes"
    );
    drop(hold);
    assert!(
        ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
            listed_ids(app) == [LATER]
        }),
        "the session found by ID is listed"
    );
}

/// A session found by ID that is not in the session cache shows `Loading…`,
/// and is listed once the list applies its refresh.
#[test]
fn id_lookup_of_session_missing_from_cache_lists_it_once_its_refresh_lands() {
    assert_an_id_lookup_lists_the_session_once_its_refresh_lands(Hold::this_rearviews_commit);
}

/// Behind another rearview's refresh, the session found by ID is listed once
/// that refresh finishes.
#[test]
fn id_lookup_behind_another_rearviews_refresh_lists_session_once_it_finishes() {
    assert_an_id_lookup_lists_the_session_once_its_refresh_lands(Hold::another_rearviews_refresh);
}

/// The actions menu's row for `action`, as drawn.
fn menu_row<'a>(shown_rows: &'a [String], action: &str) -> &'a str {
    shown_rows
        .iter()
        .find(|row| row.contains(action))
        .unwrap_or_else(|| panic!("the menu shows a {action} row:\n{}", shown_rows.join("\n")))
}

/// Every row `terminal` last drew.
fn shown_rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    let width = usize::from(buffer.area.width);
    buffer
        .content()
        .chunks(width)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect())
        .collect()
}

/// Press `Ctrl+X` and return the rows the actions menu draws.
fn actions_menu_rows(runtime: &mut Runtime, terminal: &mut Terminal<TestBackend>) -> Vec<String> {
    tick_with(
        runtime,
        terminal,
        vec![key(KeyCode::Char('x'), KeyModifiers::CONTROL)],
    );
    tick_with(runtime, terminal, Vec::new());
    shown_rows(terminal)
}

/// During the launch's own reads and writes, Delete and Rename wait for the
/// load, and the rename key reports it. The test reads their availability
/// because the gated write keeps every row out of the list, and the actions
/// menu doesn't open without a row.
#[test]
fn rename_and_delete_are_unavailable_during_launch_with_reason() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let gate = CommitGate::closed_on(cache.path());
    let mut runtime = launched_in(home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::new(SystemClock::new()),
    ));
    let mut terminal = terminal();
    assert!(runtime.app().is_loading());

    for action in [SessionAction::Delete, SessionAction::Rename] {
        let availability = runtime.app().availability(UserAction::OnSession(action));
        assert!(
            matches!(availability, ActionAvailability::Waiting(wait) if wait.menu_reason() == "list loading"),
            "{action:?} waits for the load: {availability:?}"
        );
    }
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::F(2), KeyModifiers::NONE)],
    );
    assert!(ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "Rename is unavailable while the list loads"
    ));
    drop(gate);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
}

/// While the launch waits for another rearview's rebuild, Rename and Delete
/// don't wait for the launch. The rebuild's lock keeps every row out of the
/// list, so neither action has a session to act on.
#[test]
fn rename_and_delete_dont_wait_while_launch_waits_for_another_rearviews_rebuild() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let rebuild = exclusive_lock(cache.path());
    let mut runtime = launched_in(home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    ));
    let mut terminal = terminal();
    assert!(ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "Another rearview is rebuilding"
    ));

    for action in [SessionAction::Rename, SessionAction::Delete] {
        let availability = runtime.app().availability(UserAction::OnSession(action));
        assert!(
            !matches!(availability, ActionAvailability::Waiting(_)),
            "{action:?} doesn't wait for another rearview's rebuild: {availability:?}"
        );
    }
    drop(rebuild);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
}

/// While the launch waits for another rearview's refresh, Rename and Delete
/// of a session it lists from the cache stay available.
#[test]
fn rename_and_delete_stay_available_while_launch_waits_for_another_rearviews_refresh() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let environment = home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    );
    home.rows(&environment);
    home.append(&a, 6, "written after the cache");
    let other_refresh = another_rearviews_refresh(cache.path());
    let mut runtime = launched_in(environment);
    let mut terminal = terminal();
    assert!(
        ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
            app.is_waiting_for_another_rearview() && listed_ids(app) == ["a"]
        }),
        "the launch lists the cached session while it waits for another rearview's refresh"
    );

    actions_menu_rows(&mut runtime, &mut terminal);

    assert!(
        runtime.app().is_action_available(SessionAction::Rename),
        "Rename doesn't wait for another rearview's refresh"
    );
    assert!(
        runtime.app().is_action_available(SessionAction::Delete),
        "Delete doesn't wait for another rearview's refresh"
    );
    drop(other_refresh);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
}

/// The TUI launched over `home`'s sessions `a` and `b`, ticked until the
/// launch has listed them from the cache and waits for `other_refresh`,
/// another rearview's refresh, with open available.
fn listed_behind_another_rearviews_refresh(
    home: &ClaudeHome,
    cache: &Path,
    terminal: &mut Terminal<TestBackend>,
) -> (Runtime, AnotherRearviewsRefresh) {
    let a = home.write("a", 5, &["a"]);
    home.write("b", 7, &["b"]);
    let environment = home.environment_with_cache(
        cache,
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
    );
    home.rows(&environment);
    home.append(&a, 6, "written after the cache");
    let other_refresh = another_rearviews_refresh(cache);
    let mut runtime = launched_in(environment);
    assert!(
        ticks_reach(&mut runtime, terminal, BACKGROUND_WORK_LIMIT, |app| {
            app.is_loading()
                && listed_ids(app).len() == 2
                && app.availability(UserAction::Open) == ActionAvailability::Available
        }),
        "the launch lists the cached sessions while it waits for another rearview's refresh"
    );
    (runtime, other_refresh)
}

/// The session the list's selection is on.
fn selected_id(app: &App) -> &str {
    let selected = app.selected().expect("a row is selected");
    listed_ids(app)[selected]
}

/// The session the viewer shows.
fn viewed_id(app: &App) -> &str {
    let AppMode::View(state) = app.app_mode() else {
        panic!("the viewer is open");
    };
    state
        .conversation_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("the transcript's name is its session")
}

/// True when the bottom bar draws `key`, a hint's key, in the accent
/// colour: a press acts.
fn is_hint_key_lit(terminal: &Terminal<TestBackend>, key: &str) -> bool {
    let rows = shown_rows(terminal);
    let bar = rows
        .iter()
        .rposition(|row| row.contains(key))
        .unwrap_or_else(|| panic!("no {key:?} on screen: {rows:#?}"));
    let byte = rows[bar].find(key).unwrap();
    let column = rows[bar][..byte].chars().count();
    let (red, green, blue) = crate::tui::theme::detect_theme().accent;
    terminal.backend().buffer()[(column as u16, bar as u16)].fg
        == ratatui::style::Color::Rgb(red, green, blue)
}

/// While the launch waits for another rearview's refresh, a session it
/// lists from the cache opens (`Enter`) and selects (`Ctrl+O`).
#[test]
fn open_and_select_while_launch_waits_for_another_rearviews_refresh() {
    let home = ClaudeHome::new();
    let cache = admitted_cache();
    let mut terminal = terminal();
    let (mut runtime, other_refresh) =
        listed_behind_another_rearviews_refresh(&home, cache.path(), &mut terminal);
    let selected = selected_id(runtime.app()).to_owned();

    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Enter, KeyModifiers::NONE)],
    );
    tick_until(&mut runtime, &mut terminal, |app| {
        matches!(app.app_mode(), AppMode::View(_))
    });
    let opened_while_loading = runtime.app().is_loading();
    let opened = viewed_id(runtime.app()).to_owned();
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );
    let tick = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('o'), KeyModifiers::CONTROL)],
    );

    assert!(opened_while_loading, "the session opens during the wait");
    assert_eq!(opened, selected, "the viewer shows the selected session");
    let Tick::Exit(Action::Select(path)) = tick else {
        panic!("Ctrl+O selects the session");
    };
    assert_eq!(
        path.file_stem().and_then(|stem| stem.to_str()),
        Some(selected.as_str())
    );
    drop(other_refresh);
}

/// The launch's end, arriving while the viewer shows a session opened
/// during the wait for another rearview's refresh, leaves the list's
/// selection on that session when the load's sort moves its row: the
/// launch lists an older Claude Code session before a newer Codex one.
#[test]
fn launch_ending_under_open_viewer_keeps_selection_on_opened_session() {
    use crate::history::provider::contract_tests::{kept_storage_under, registered_fixtures};
    let january_message = |minute: u32, text: &str| {
        serde_json::json!({
            "type": "user",
            "timestamp": format!("2026-01-01T12:{minute:02}:00Z"),
            "message": {"role": "user", "content": text}
        })
    };
    let claude_home = ClaudeHome::new();
    claude_home.write_records("older", &[january_message(0, "older")]);
    let codex = registered_fixtures()
        .into_iter()
        .find(|fixture| fixture.provider().source() == crate::history::Source::Codex)
        .unwrap();
    let codex_home = tempfile::tempdir().unwrap();
    codex.write_session(codex_home.path(), codex.ids().session);
    let cache = admitted_cache();
    let environment = Environment::new(
        vec![
            claude_home.storage(),
            kept_storage_under(codex, codex_home.path()),
        ],
        cache.path().to_path_buf(),
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
        Arc::new(crate::history::provider::walk::SystemLister),
    );
    let mut terminal = terminal();
    let mut first_launch = launched_in(environment.clone());
    tick_until(&mut first_launch, &mut terminal, |app| !app.is_loading());
    drop(first_launch);
    claude_home.write_records(
        "older",
        &[
            january_message(0, "older"),
            january_message(1, "written after the cache"),
        ],
    );
    let other_refresh = another_rearviews_refresh(cache.path());
    let mut runtime = launched_in(environment);
    assert!(
        ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
            app.is_loading() && app.availability(UserAction::Open) == ActionAvailability::Available
        }),
        "the launch lists the cached sessions while it waits for another rearview's refresh"
    );
    let listed_while_loading = listed_ids(runtime.app()).len();
    let opened = selected_id(runtime.app()).to_owned();
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Enter, KeyModifiers::NONE)],
    );
    tick_until(&mut runtime, &mut terminal, |app| {
        matches!(app.app_mode(), AppMode::View(_))
    });

    drop(other_refresh);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    let viewer_stays = matches!(runtime.app().app_mode(), AppMode::View(_));
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Esc, KeyModifiers::NONE)],
    );

    assert_eq!(listed_while_loading, 2);
    assert_eq!(opened, "older");
    assert!(viewer_stays, "the viewer stays open when the launch ends");
    assert_eq!(
        listed_ids(runtime.app()),
        [codex.ids().session, "older"],
        "the load's sort moves the opened session"
    );
    assert_eq!(selected_id(runtime.app()), opened);
}

/// After another rearview's refresh ends, while the launch reads the
/// changes under its own refresh, a session it listed from the cache opens
/// (`Enter`), and the bar shows the open hint lit.
#[test]
fn open_after_another_rearviews_refresh_ends_while_launch_reads_changes() {
    let home = ClaudeHome::new();
    let cache = admitted_cache();
    let mut terminal = terminal();
    let (mut runtime, other_refresh) =
        listed_behind_another_rearviews_refresh(&home, cache.path(), &mut terminal);
    let (release_write, write_released) = std::sync::mpsc::channel::<()>();
    let write_released = std::sync::Mutex::new(write_released);
    let held_write = test_hooks::run_at_the_first_data_commit(cache.path(), move || {
        let _ = write_released.lock().unwrap().recv();
    });
    drop(other_refresh);
    assert!(
        ticks_reach(&mut runtime, &mut terminal, BACKGROUND_WORK_LIMIT, |app| {
            app.is_loading() && !app.is_waiting_for_another_rearview()
        }),
        "the launch reads the changes under its own refresh"
    );
    tick_with(&mut runtime, &mut terminal, Vec::new());
    let is_open_hint_lit = is_hint_key_lit(&terminal, "Enter");
    let selected = selected_id(runtime.app()).to_owned();

    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Enter, KeyModifiers::NONE)],
    );
    tick_until(&mut runtime, &mut terminal, |app| {
        matches!(app.app_mode(), AppMode::View(_))
    });

    assert!(is_open_hint_lit, "the open hint is lit");
    assert!(
        runtime.app().is_loading(),
        "the session opens before the launch ends"
    );
    assert_eq!(viewed_id(runtime.app()), selected);
    drop(release_write);
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    drop(held_write);
}

/// Press `Ctrl+R` in the list while `hold` keeps the list refresh from
/// finishing, and return the rows of the actions menu drawn meanwhile.
fn actions_menu_during_a_list_refresh(hold: impl FnOnce(&Path) -> Hold) -> Vec<String> {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    home.append(&a, 6, "written after the launch");
    let hold = hold(cache.path());
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    tick_until(&mut runtime, &mut terminal, |app| hold.is_holding(app));

    let rows = actions_menu_rows(&mut runtime, &mut terminal);
    drop(hold);
    rows
}

/// During a list `Ctrl+R`'s own reads and writes, the actions menu greys
/// Delete and Rename with the reason.
#[test]
fn rename_and_delete_are_unavailable_during_list_refresh_with_reason() {
    let rows = actions_menu_during_a_list_refresh(Hold::this_rearviews_commit);

    assert!(menu_row(&rows, "Delete…").contains("list refreshing"));
    assert!(menu_row(&rows, "Rename…").contains("list refreshing"));
}

/// While a list `Ctrl+R` waits for another rearview's refresh, Rename and
/// Delete stay available.
#[test]
fn rename_and_delete_stay_available_while_list_refresh_waits_for_another_rearview() {
    let rows = actions_menu_during_a_list_refresh(Hold::another_rearviews_refresh);

    assert!(
        !menu_row(&rows, "Delete…").contains("refreshing"),
        "Delete doesn't wait for another rearview's refresh"
    );
    assert!(
        !menu_row(&rows, "Rename…").contains("refreshing"),
        "Rename doesn't wait for another rearview's refresh"
    );
}

/// The actions menu of the open session while `hold` keeps that session's
/// refresh from finishing, then of the other listed session.
fn actions_menus_during_a_session_refresh(
    hold: impl FnOnce(&Path) -> Hold,
) -> (Vec<String>, Vec<String>) {
    let home = ClaudeHome::new();
    home.write("b", 5, &["b"]);
    let a = home.write("a", 10, &["a"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    open_the_selected_session(&mut runtime, &mut terminal);
    home.append(&a, 11, "written after the launch");
    let hold = hold(cache.path());
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    tick_until(&mut runtime, &mut terminal, |app| hold.is_holding(app));

    let refreshing = actions_menu_rows(&mut runtime, &mut terminal);
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Char('q'), KeyModifiers::NONE),
            key(KeyCode::Down, KeyModifiers::NONE),
        ],
    );
    let other = actions_menu_rows(&mut runtime, &mut terminal);
    drop(hold);
    (refreshing, other)
}

/// During a session's own refresh, only that session's rename and delete
/// wait.
#[test]
fn only_refreshing_sessions_rename_and_delete_wait_during_its_refresh() {
    let (refreshing, other) = actions_menus_during_a_session_refresh(Hold::this_rearviews_commit);

    assert!(menu_row(&refreshing, "Rename…").contains("refreshing"));
    assert!(menu_row(&refreshing, "Delete…").contains("refreshing"));
    assert!(
        !menu_row(&other, "Rename…").contains("refreshing"),
        "another session's rename doesn't wait for this session's refresh"
    );
}

/// While a session's refresh waits for another rearview's refresh, that
/// session's rename and delete stay available.
#[test]
fn sessions_rename_and_delete_stay_available_while_its_refresh_waits_for_another_rearview() {
    let (refreshing, _) = actions_menus_during_a_session_refresh(Hold::another_rearviews_refresh);

    assert!(
        !menu_row(&refreshing, "Rename…").contains("refreshing"),
        "Rename doesn't wait for another rearview's refresh"
    );
    assert!(
        !menu_row(&refreshing, "Delete…").contains("refreshing"),
        "Delete doesn't wait for another rearview's refresh"
    );
}

/// The actions menu of the open session once its refresh finished, its
/// outcome waiting for the viewer to close, while `meanwhile`, started on
/// the cache after that refresh, holds.
fn actions_menu_after_a_refresh_behind_the_viewer<T>(
    meanwhile: impl FnOnce(&Path) -> T,
) -> Vec<String> {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    open_the_selected_session(&mut runtime, &mut terminal);
    home.append(&a, 6, "written after the launch");
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    assert!(ticks_show(
        &mut runtime,
        &mut terminal,
        BACKGROUND_WORK_LIMIT,
        "written after the launch"
    ));
    let _held = meanwhile(cache.path());

    actions_menu_rows(&mut runtime, &mut terminal)
}

/// A finished session refresh whose outcome waits for the viewer to close
/// leaves the session's rename and delete available.
#[test]
fn finished_refresh_waiting_for_viewer_to_close_leaves_rename_and_delete_available() {
    let rows = actions_menu_after_a_refresh_behind_the_viewer(|_| ());

    assert!(
        !menu_row(&rows, "Rename…").contains("refreshing"),
        "Rename doesn't wait for an outcome the viewer holds back"
    );
    assert!(
        !menu_row(&rows, "Delete…").contains("refreshing"),
        "Delete doesn't wait for an outcome the viewer holds back"
    );
}

/// A finished session refresh whose outcome waits for the viewer to close,
/// with another rearview refreshing, leaves the session's rename and delete
/// available.
#[test]
fn finished_refresh_behind_viewer_and_another_rearviews_refresh_leave_rename_and_delete_available()
{
    let rows = actions_menu_after_a_refresh_behind_the_viewer(another_rearviews_refresh);

    assert!(
        !menu_row(&rows, "Rename…").contains("refreshing"),
        "Rename doesn't wait for an outcome the viewer holds back"
    );
    assert!(
        !menu_row(&rows, "Delete…").contains("refreshing"),
        "Delete doesn't wait for an outcome the viewer holds back"
    );
}

/// Another rearview's refresh alone doesn't block rename or delete.
#[test]
fn another_rearviews_refresh_doesnt_block_rename_or_delete() {
    let home = ClaudeHome::new();
    home.write("a", 5, &["a"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    let other_refresh = another_rearviews_refresh(cache.path());

    actions_menu_rows(&mut runtime, &mut terminal);

    assert!(runtime.app().is_action_available(SessionAction::Rename));
    assert!(runtime.app().is_action_available(SessionAction::Delete));
    drop(other_refresh);
}

/// Fail each write of a session's catalogue row to the cache in `base`, as
/// `fail_session_row_writes` does, counting each attempt in `attempts`.
fn fail_each_session_row_write(
    base: &Path,
    attempts: &Arc<std::sync::atomic::AtomicUsize>,
) -> test_hooks::Installed {
    crate::history::sqlite_cache::refresh::tests::fail_session_row_writes(base);
    let attempts = Arc::clone(attempts);
    test_hooks::on_every_connection(base, move |connection| {
        let attempts = Arc::clone(&attempts);
        connection
            .update_hook(Some(
                move |action: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                    if table == "sessions"
                        && matches!(
                            action,
                            rusqlite::hooks::Action::SQLITE_INSERT
                                | rusqlite::hooks::Action::SQLITE_UPDATE
                        )
                    {
                        attempts.fetch_add(1, Ordering::SeqCst);
                    }
                },
            ))
            .unwrap();
    })
}

/// Tick `runtime` without terminal input until `done` returns true, advancing
/// `clock`, the app's, by each whole wait the runtime asks for, and sleeping
/// at most 5 ms of real time per tick for background work. False when `done`
/// still returns false after [`BACKGROUND_WORK_LIMIT`] of real time. Each
/// tick advances the clock by at least 1 ms: a status expires once its
/// lifetime has passed, not at the instant it ends.
fn tick_on_clock_until(
    runtime: &mut Runtime,
    terminal: &mut Terminal<TestBackend>,
    clock: &TestClock,
    mut done: impl FnMut(&Runtime, &Terminal<TestBackend>) -> bool,
) -> bool {
    let started = Instant::now();
    while started.elapsed() < BACKGROUND_WORK_LIMIT {
        if done(runtime, terminal) {
            return true;
        }
        runtime
            .tick(terminal, &mut |wait| {
                std::thread::sleep(wait.min(Duration::from_millis(5)));
                clock.advance(wait.max(Duration::from_millis(1)));
                Ok(Vec::new())
            })
            .unwrap();
    }
    done(runtime, terminal)
}

/// True while no job runs, no session refresh is requested or awaited, and
/// the viewer doesn't read the open session.
fn is_settled(runtime: &Runtime) -> bool {
    let app = runtime.app();
    !runtime.supervisor.is_running_a_job()
        && !app.is_session_refresh_requested()
        && !app.is_awaiting_refresh()
        && !app.is_reading_open_session()
}

/// The app's time a test lets pass to see that nothing refreshes a failed
/// session: past the status's lifetime and several checks of its transcripts.
const NOTHING_CHANGES_FOR: Duration = Duration::from_secs(10);

/// Tick `runtime` on `clock` for [`NOTHING_CHANGES_FOR`] of the app's time,
/// then until no refresh is pending.
fn tick_while_nothing_changes(
    runtime: &mut Runtime,
    terminal: &mut Terminal<TestBackend>,
    clock: &TestClock,
) {
    let start = clock.now();
    assert!(
        tick_on_clock_until(runtime, terminal, clock, |runtime, _| {
            clock.elapsed_since(start) >= NOTHING_CHANGES_FOR && is_settled(runtime)
        }),
        "the TUI settles while nothing changes"
    );
}

/// The TUI launched over `home`'s one session `a` with its cache in `cache`
/// on `clock`, `a` grown since its launch and opened in the viewer once
/// `fail` is installed.
fn opened_after_growth_with(
    home: &ClaudeHome,
    cache: &Path,
    clock: &Arc<TestClock>,
    terminal: &mut Terminal<TestBackend>,
    a: &Path,
    fail: impl FnOnce(),
) -> Runtime {
    let mut runtime = launched_in(home.environment_with_cache(
        cache,
        ProcessIdentity::default(),
        Arc::clone(clock) as Arc<dyn Clock>,
    ));
    tick_until(&mut runtime, terminal, |app| !app.is_loading());
    home.append(a, 6, "newest question");
    fail();
    open_the_selected_session(&mut runtime, terminal);
    runtime
}

/// The TUI with session `a` open, grown since the launch, once `fail` failed
/// an attempt to write it and the TUI recorded the failure; and the attempts
/// so far.
struct FailingWrites {
    home: ClaudeHome,
    a: PathBuf,
    clock: Arc<TestClock>,
    terminal: Terminal<TestBackend>,
    runtime: Runtime,
    attempts: Arc<std::sync::atomic::AtomicUsize>,
    /// The hook that fails the session's writes, until it is dropped with
    /// this value.
    _failure_hook: test_hooks::Installed,
    // Declared after `runtime`. The runtime has the database open until it
    // drops.
    _cache: TemporaryCacheDirectory,
}

/// True while the status bar shows a refresh's failure.
fn shows_refresh_failed(runtime: &Runtime) -> bool {
    shows_status(runtime, |message| message.starts_with("Refresh failed: "))
}

/// True while the status bar shows a status that `is_shown` accepts: an
/// expired status stays recorded but isn't shown.
fn shows_status(runtime: &Runtime, is_shown: impl Fn(&str) -> bool) -> bool {
    let app = runtime.app();
    app.status_message_remaining().is_some()
        && app
            .status_message()
            .is_some_and(|(message, _)| is_shown(message))
}

impl FailingWrites {
    fn start(
        fail: impl FnOnce(&Path, &Arc<std::sync::atomic::AtomicUsize>) -> test_hooks::Installed,
    ) -> Self {
        Self::start_over(|home| home.write("a", 5, &["first question"]), fail)
    }

    /// [`Self::start`] over the session `write` writes in its home.
    fn start_over(
        write: impl FnOnce(&ClaudeHome) -> PathBuf,
        fail: impl FnOnce(&Path, &Arc<std::sync::atomic::AtomicUsize>) -> test_hooks::Installed,
    ) -> Self {
        let home = ClaudeHome::new();
        let a = write(&home);
        let cache = admitted_cache();
        let clock = Arc::new(TestClock::default());
        let mut terminal = terminal();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut failure_hook = None;
        let mut runtime =
            opened_after_growth_with(&home, cache.path(), &clock, &mut terminal, &a, || {
                failure_hook = Some(fail(cache.path(), &attempts));
            });
        assert!(
            tick_on_clock_until(&mut runtime, &mut terminal, &clock, |runtime, _| {
                shows_refresh_failed(runtime)
            }),
            "the viewer reports the failed refresh"
        );
        assert!(
            attempts.load(Ordering::SeqCst) >= 1,
            "the session's write was attempted"
        );
        Self {
            home,
            a,
            clock,
            terminal,
            runtime,
            attempts,
            _failure_hook: failure_hook.expect("the failure is installed"),
            _cache: cache,
        }
    }

    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }

    /// The attempts to write the session while nothing changes for
    /// [`NOTHING_CHANGES_FOR`] of the app's time.
    fn attempts_while_nothing_changes(&mut self) -> usize {
        let before = self.attempts();
        tick_while_nothing_changes(&mut self.runtime, &mut self.terminal, &self.clock);
        self.attempts() - before
    }

    /// Tick until the viewer reports a failed refresh.
    fn tick_until_refresh_failed(&mut self) -> bool {
        tick_on_clock_until(
            &mut self.runtime,
            &mut self.terminal,
            &self.clock,
            |runtime, _| shows_refresh_failed(runtime),
        )
    }
}

/// An open session whose write fails mid-batch each time isn't written again
/// while nothing changes.
#[test]
fn open_session_whose_write_fails_each_time_doesnt_refresh_again_while_nothing_changes() {
    let mut failing = FailingWrites::start(fail_each_session_row_write);

    assert_eq!(
        failing.attempts_while_nothing_changes(),
        0,
        "the session isn't written again while nothing changes"
    );
}

/// An open session with a sub-agent transcript, whose write fails each
/// time, isn't written again while nothing changes: the check of its
/// transcripts stamps the sub-agent transcript as discovery does.
#[test]
fn open_session_with_subagent_whose_write_fails_doesnt_refresh_again_while_nothing_changes() {
    let mut failing = FailingWrites::start_over(
        |home| {
            let a = home.write("a", 5, &["first question"]);
            home.write_subagent(&a, "helper", 5, &["a task"]);
            a
        },
        fail_each_session_row_write,
    );

    assert_eq!(
        failing.attempts_while_nothing_changes(),
        0,
        "the session isn't written again while its transcripts don't change"
    );
}

/// [`fail_session_writes`], counting each failed commit in `attempts`.
fn fail_and_count_session_commits(
    base: &Path,
    attempts: &Arc<std::sync::atomic::AtomicUsize>,
) -> test_hooks::Installed {
    let attempts = Arc::clone(attempts);
    test_hooks::on_every_connection(base, move |connection| {
        if connection.is_readonly(rusqlite::MAIN_DB).unwrap() {
            return;
        }
        let changes_a_session = Arc::new(AtomicBool::new(false));
        let changed = Arc::clone(&changes_a_session);
        connection
            .update_hook(Some(
                move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                    if table != "refresh_state" {
                        changed.store(true, Ordering::SeqCst);
                    }
                },
            ))
            .unwrap();
        let attempts = Arc::clone(&attempts);
        connection
            .commit_hook(Some(move || {
                let fails = changes_a_session.swap(false, Ordering::SeqCst);
                if fails {
                    attempts.fetch_add(1, Ordering::SeqCst);
                }
                fails
            }))
            .unwrap();
    })
}

/// An open session whose commit fails each time, revoking the owner's write
/// permission, isn't written again while nothing changes.
#[test]
fn open_session_whose_commit_fails_each_time_doesnt_refresh_again_while_nothing_changes() {
    let mut failing = FailingWrites::start(fail_and_count_session_commits);

    assert_eq!(
        failing.attempts_while_nothing_changes(),
        0,
        "the session's commit isn't attempted again while nothing changes"
    );
}

#[test]
fn open_session_whose_write_fails_shows_refresh_failed_without_updating() {
    let mut failing = FailingWrites::start(fail_each_session_row_write);

    assert!(
        !failing.runtime.app().is_open_session_updating(),
        "the viewer doesn't show the session as updating"
    );
    let status = failing
        .runtime
        .app()
        .status_message()
        .map(|(message, _)| message.clone())
        .unwrap_or_default();
    assert!(
        status.starts_with("Refresh failed: ") && status.contains("injected session write failure"),
        "the status names the failed write: {status}"
    );
    tick_while_nothing_changes(&mut failing.runtime, &mut failing.terminal, &failing.clock);
    assert!(
        !shown_text(&failing.terminal).contains("Refresh failed"),
        "the status shows once and clears"
    );
}

/// An open session whose write failed is written once more after its
/// transcript changes while the TUI waits for input, at the next check of
/// its transcripts, without the user's refresh.
#[test]
fn open_session_whose_write_failed_is_written_again_once_its_transcript_changes() {
    let mut failing = FailingWrites::start(fail_each_session_row_write);
    tick_while_nothing_changes(&mut failing.runtime, &mut failing.terminal, &failing.clock);
    let before = failing.attempts();

    let changed = failing.clock.now();
    let (home, a, clock) = (&failing.home, &failing.a, &failing.clock);
    failing
        .runtime
        .tick(&mut failing.terminal, &mut |wait| {
            // The transcript changes as the TUI begins to wait for input.
            home.append(a, 7, "latest question");
            clock.advance(wait.max(Duration::from_millis(1)));
            Ok(Vec::new())
        })
        .unwrap();
    assert!(
        tick_on_clock_until(
            &mut failing.runtime,
            &mut failing.terminal,
            &failing.clock,
            |runtime, _| !is_settled(runtime)
        ),
        "the change starts a refresh"
    );
    let noticed_after = failing.clock.elapsed_since(changed);
    let clock = Arc::clone(&failing.clock);
    assert!(
        tick_on_clock_until(
            &mut failing.runtime,
            &mut failing.terminal,
            &clock,
            |runtime, _| is_settled(runtime)
        ),
        "the refresh ends"
    );

    assert!(
        noticed_after <= Duration::from_secs(2),
        "the next check, a second apart, notices the change, not the end of an \
         idle wait: {noticed_after:?}"
    );
    assert_eq!(
        failing.attempts() - before,
        1,
        "the session is written once more after its transcript changes"
    );
}

/// Reopening a session whose write failed, while its transcripts are
/// unchanged, refreshes it once more. That refresh fails too: the viewer
/// shows `Refresh failed:` again, and nothing refreshes the session while
/// nothing changes.
#[test]
fn reopened_session_whose_write_failed_is_refreshed_once_more() {
    let mut failing = FailingWrites::start(fail_each_session_row_write);
    let first_open = failing.attempts();
    tick_while_nothing_changes(&mut failing.runtime, &mut failing.terminal, &failing.clock);
    let before = failing.attempts();

    tick_with(
        &mut failing.runtime,
        &mut failing.terminal,
        vec![key(KeyCode::Char('q'), KeyModifiers::NONE)],
    );
    open_the_selected_session(&mut failing.runtime, &mut failing.terminal);

    assert!(
        failing.tick_until_refresh_failed(),
        "the viewer reports the reopen's failed refresh"
    );
    assert_eq!(
        failing.attempts() - before,
        first_open,
        "the reopen refreshes the session once, as the first open did"
    );
    assert_eq!(
        failing.attempts_while_nothing_changes(),
        0,
        "the session isn't written again while nothing changes"
    );
}

/// The text the export in
/// [`export_asked_for_after_failed_write_reports_failed_read_once_its_refresh_fails`]
/// put on the clipboard.
static EXPORTED_AFTER_FAILED_WRITE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// A plain-text export asked for after the open session's write failed,
/// while its transcripts are unchanged, refreshes the session once more.
/// Once that refresh fails too, the export reports the failed read without
/// copying the older copy, as an export asked for before the failure does.
#[test]
fn export_asked_for_after_failed_write_reports_failed_read_once_its_refresh_fails() {
    let mut failing = FailingWrites::start(fail_each_session_row_write);
    tick_while_nothing_changes(&mut failing.runtime, &mut failing.terminal, &failing.clock);
    failing
        .runtime
        .app_mut()
        .set_clipboard_writer_for_test(|text| {
            *EXPORTED_AFTER_FAILED_WRITE.lock().unwrap() = text.to_owned();
            Ok(crate::tui::export::ClipboardDestination::System)
        });
    let before = failing.attempts();

    tick_with(
        &mut failing.runtime,
        &mut failing.terminal,
        vec![
            key(KeyCode::Char('y'), KeyModifiers::NONE),
            key(KeyCode::Char('2'), KeyModifiers::NONE),
        ],
    );

    assert!(
        tick_on_clock_until(
            &mut failing.runtime,
            &mut failing.terminal,
            &failing.clock,
            |runtime, _| shows_status(runtime, |message| {
                message == "Refresh failed: the session could not be read"
            })
        ),
        "the export reports the failed read once its refresh fails"
    );
    assert!(
        EXPORTED_AFTER_FAILED_WRITE.lock().unwrap().is_empty(),
        "the export doesn't copy the older copy"
    );
    assert!(
        failing.attempts() > before,
        "the export refreshes the session"
    );
    assert_eq!(
        failing.attempts_while_nothing_changes(),
        0,
        "the session isn't written again while nothing changes"
    );
}

/// A list `Ctrl+R` whose write of a changed session fails each time doesn't
/// write that session again while nothing changes.
#[test]
fn list_refresh_whose_write_fails_each_time_doesnt_write_session_again() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let clock = Arc::new(TestClock::default());
    let mut terminal = terminal();
    let mut runtime = launched_in(home.environment_with_cache(
        cache.path(),
        ProcessIdentity::default(),
        Arc::clone(&clock) as Arc<dyn Clock>,
    ));
    tick_until(&mut runtime, &mut terminal, |app| !app.is_loading());
    home.append(&a, 6, "newest question");
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let failure_hook = fail_each_session_row_write(cache.path(), &attempts);
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    assert!(
        tick_on_clock_until(&mut runtime, &mut terminal, &clock, |runtime, _| {
            attempts.load(Ordering::SeqCst) >= 1
                && !runtime.app().is_refreshing()
                && is_settled(runtime)
        }),
        "the list refresh attempts the session's write and ends"
    );
    let failed = attempts.load(Ordering::SeqCst);

    tick_while_nothing_changes(&mut runtime, &mut terminal, &clock);
    drop(failure_hook);

    assert_eq!(
        attempts.load(Ordering::SeqCst),
        failed,
        "the session isn't written again while nothing changes"
    );
}

/// [`fail_acquisitions`] of the cache in `base`, counting each write to its
/// refresh state in `attempts`.
fn fail_each_acquisition(
    base: &Path,
    attempts: &Arc<std::sync::atomic::AtomicUsize>,
) -> test_hooks::Installed {
    fail_acquisitions(base);
    let attempts = Arc::clone(attempts);
    test_hooks::on_every_connection(base, move |connection| {
        let attempts = Arc::clone(&attempts);
        connection
            .update_hook(Some(
                move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                    if table == "refresh_state" {
                        attempts.fetch_add(1, Ordering::SeqCst);
                    }
                },
            ))
            .unwrap();
    })
}

/// An open session whose refresh failed as a whole, at acquiring refresh
/// ownership, isn't refreshed again while nothing changes; once
/// acquisitions succeed and its transcript changes, it shows the newest
/// messages.
#[test]
fn open_session_whose_refresh_failed_as_a_whole_shows_newest_messages_once_it_changes() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let clock = Arc::new(TestClock::default());
    let mut terminal = terminal();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut failing_acquisitions = None;
    let mut runtime =
        opened_after_growth_with(&home, cache.path(), &clock, &mut terminal, &a, || {
            failing_acquisitions = Some(fail_each_acquisition(cache.path(), &attempts));
        });
    assert!(
        tick_on_clock_until(&mut runtime, &mut terminal, &clock, |runtime, _| {
            shows_refresh_failed(runtime)
        }),
        "the viewer reports the failed refresh"
    );
    let failed_attempts = attempts.load(Ordering::SeqCst);
    assert!(
        failed_attempts >= 1,
        "the refresh tried to acquire ownership"
    );
    allow_acquisitions(cache.path());
    tick_while_nothing_changes(&mut runtime, &mut terminal, &clock);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        failed_attempts,
        "the session isn't refreshed again while nothing changes"
    );

    home.append(&a, 7, "latest question");

    assert!(
        tick_on_clock_until(&mut runtime, &mut terminal, &clock, |_, terminal| {
            shown_text(terminal).contains("latest question")
        }),
        "the session is refreshed once its transcript changes"
    );
    drop(failing_acquisitions);
}

/// The open session's transcript changes again while its `Ctrl+R` refresh
/// waits for another rearview's refresh, and the refresh then fails as a
/// whole at taking ownership: the change is noticed after the failure, and
/// the viewer shows the newest messages.
#[test]
fn transcript_changed_while_refresh_waits_for_ownership_is_read_again_after_its_failure() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = launched_over_cache(&home, cache.path(), &mut terminal);
    open_the_selected_session(&mut runtime, &mut terminal);
    home.append(&a, 6, "newer question");
    let mut other_rearviews_refresh = another_rearviews_refresh(cache.path());
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('r'), KeyModifiers::CONTROL)],
    );
    tick_until(
        &mut runtime,
        &mut terminal,
        App::is_waiting_for_another_rearview,
    );

    home.append(&a, 7, "newest question");
    other_rearviews_refresh.end_batch();
    fail_acquisitions(cache.path());
    drop(other_rearviews_refresh);
    // Hand the outcome to the app without a tick: a tick would also start
    // the next refresh while acquisitions still fail.
    let started = Instant::now();
    let outcome = loop {
        match runtime.supervisor.next_message() {
            Some(JobMessage::Refresh(outcome)) => break outcome,
            Some(_) => panic!("the running job is a refresh"),
            None => {}
        }
        assert!(
            started.elapsed() < BACKGROUND_WORK_LIMIT,
            "the refresh ends once the other rearview's refresh ends"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    runtime.app_mut().finish_refresh(outcome);
    assert!(
        shows_refresh_failed(&runtime),
        "the refresh failed at taking ownership after its wait"
    );
    allow_acquisitions(cache.path());

    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "newest question"
        ),
        "the message written while the refresh waited shows once that refresh failed"
    );
}

/// The TUI launched over `count` Codex sessions written under `home` (see
/// [`codex_sessions_under`]), with the session cache in `cache` (the test's
/// own when `None`), ticked on `terminal` until Delete is available on the
/// selected session.
fn launched_over_codex_sessions(
    home: &Path,
    count: usize,
    cache: Option<&Path>,
    terminal: &mut Terminal<TestBackend>,
) -> Runtime {
    let (storage, _) = codex_sessions_under(home, count);
    let mut runtime = launched_in(
        crate::history::environment::test_support::real_time_environment(vec![storage], cache),
    );
    tick_until(&mut runtime, terminal, |app| {
        !app.is_loading() && app.is_action_available(SessionAction::Delete)
    });
    runtime
}

/// The session of the list's selected row.
fn selected_session(app: &App) -> PathBuf {
    let row = app.selected().expect("a row is selected");
    app.conversations()[app.filtered()[row]].path.clone()
}

/// The key presses that delete the selected session through the actions
/// menu.
fn delete_keys() -> Vec<Event> {
    vec![
        key(KeyCode::Char('x'), KeyModifiers::CONTROL),
        key(KeyCode::Char('d'), KeyModifiers::NONE),
        key(KeyCode::Char('y'), KeyModifiers::NONE),
    ]
}

/// Tick `runtime` without terminal input until it leaves the TUI; returns
/// the action it leaves with.
fn tick_until_exit(runtime: &mut Runtime, terminal: &mut Terminal<TestBackend>) -> Action {
    let started = Instant::now();
    loop {
        let tick = runtime
            .tick(terminal, &mut |wait| {
                std::thread::sleep(wait.min(Duration::from_millis(10)));
                Ok(Vec::new())
            })
            .unwrap();
        if let Tick::Exit(action) = tick {
            return action;
        }
        assert!(
            started.elapsed() < BACKGROUND_WORK_LIMIT,
            "the TUI leaves once the confirmed changes have run"
        );
    }
}

/// The stderr report `runtime` writes after leaving the TUI.
fn exit_report(runtime: &mut Runtime) -> String {
    let mut report = Vec::new();
    runtime.write_exit_report(&mut report).unwrap();
    String::from_utf8(report).unwrap()
}

#[test]
fn quit_while_delete_is_queued_deletes_session_before_leaving() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = terminal();
    let mut runtime = launched_over_codex_sessions(home.path(), 2, None, &mut terminal);
    let deleted = selected_session(runtime.app());

    let mut keys = delete_keys();
    keys.push(key(KeyCode::Esc, KeyModifiers::NONE));
    let tick = tick_with(&mut runtime, &mut terminal, keys);

    assert!(
        matches!(tick, Tick::Continue),
        "the quit waits for the queued delete"
    );
    assert!(
        matches!(tick_until_exit(&mut runtime, &mut terminal), Action::Quit),
        "the TUI then quits"
    );
    assert!(!deleted.exists(), "the delete ran before the TUI left");
    assert_eq!(
        exit_report(&mut runtime),
        "",
        "the report is empty once every change ran"
    );
}

#[test]
fn delete_failing_while_quit_waits_is_reported_after_leaving() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = terminal();
    let mut runtime = launched_over_codex_sessions(home.path(), 2, None, &mut terminal);
    let deleted = selected_session(runtime.app());
    let title = runtime.app().listed_title(&deleted);
    let mut keys = delete_keys();
    keys.push(key(KeyCode::Esc, KeyModifiers::NONE));
    tick_with(&mut runtime, &mut terminal, keys);

    std::fs::remove_file(&deleted).unwrap();
    tick_until_exit(&mut runtime, &mut terminal);

    let report = exit_report(&mut runtime);
    assert!(
        report.starts_with(&format!("Failed to delete \"{title}\": "))
            && report.lines().count() == 1,
        "the report names the session whose delete failed, and the error: {report:?}"
    );
}

#[test]
fn second_quit_while_delete_waits_leaves_at_once_and_reports_it_not_deleted() {
    let home = tempfile::tempdir().unwrap();
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime =
        launched_over_codex_sessions(home.path(), 3, Some(cache.path()), &mut terminal);
    let deleted = selected_session(runtime.app());
    let _other_rearviews_refresh = another_rearviews_refresh(cache.path());
    let mut keys = delete_keys();
    keys.push(key(KeyCode::Esc, KeyModifiers::NONE));
    tick_with(&mut runtime, &mut terminal, keys);
    tick_until(
        &mut runtime,
        &mut terminal,
        App::is_waiting_for_another_rearview,
    );
    let selected_while_waiting = selected_session(runtime.app());
    tick_with(
        &mut runtime,
        &mut terminal,
        vec![
            key(KeyCode::Down, KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
        ],
    );
    assert_eq!(
        selected_session(runtime.app()),
        selected_while_waiting,
        "Down doesn't move the selection to the third row while the delete waits"
    );
    assert!(
        matches!(runtime.app().app_mode(), AppMode::List) && !runtime.app().is_opening(),
        "Enter doesn't open a session while the delete waits"
    );

    let second_quit = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('c'), KeyModifiers::CONTROL)],
    );

    assert!(
        matches!(second_quit, Tick::Exit(Action::Quit)),
        "a second quit leaves while the delete waits"
    );
    assert_eq!(
        exit_report(&mut runtime),
        "Not deleted: 1 session\n",
        "the report counts the delete not carried out"
    );
    assert!(deleted.exists(), "the session is not deleted");
}

#[test]
fn resume_from_viewer_while_delete_waits_shows_list_with_delete_in_progress() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = terminal();
    let mut runtime = launched_over_codex_sessions(home.path(), 2, None, &mut terminal);
    open_the_selected_session(&mut runtime, &mut terminal);
    let open = selected_session(runtime.app());
    let other = runtime
        .app()
        .conversations()
        .iter()
        .map(|row| row.path.clone())
        .find(|path| *path != open)
        .expect("two sessions are listed");
    runtime.app_mut().request_delete(&other);

    let tick = runtime.begin_exit(Action::Resume(open));

    assert!(
        matches!(tick, Tick::Continue),
        "the resume waits for the queued delete"
    );
    assert!(
        matches!(runtime.app().app_mode(), AppMode::List),
        "the list shows while the delete runs"
    );
    assert!(
        runtime.app().held_exit_status_text().is_some(),
        "the bar shows that leaving waits for the delete"
    );
}

#[test]
fn leaving_to_resume_session_being_deleted_is_refused_with_reason() {
    let home = tempfile::tempdir().unwrap();
    let mut terminal = terminal();
    let mut runtime = launched_over_codex_sessions(home.path(), 2, None, &mut terminal);
    let deleted = selected_session(runtime.app());
    runtime.app_mut().request_delete(&deleted);

    let tick = runtime.begin_exit(Action::Resume(deleted));

    assert!(matches!(tick, Tick::Continue), "the TUI stays");
    assert_eq!(
        runtime
            .app()
            .status_message()
            .map(|(message, _)| message.as_str()),
        Some("Session is being deleted"),
        "the status reports why"
    );
    assert!(runtime.held_exit.is_none(), "the resume is not held");
}

#[test]
fn q_leaves_file_opened_directly_while_quit_waits_for_rename() {
    let home = ClaudeHome::new();
    let a = home.write("a", 5, &["first question"]);
    let cache = admitted_cache();
    let mut terminal = terminal();
    let mut runtime = opened_directly(
        &a,
        home.environment_with_cache(
            cache.path(),
            ProcessIdentity::default(),
            Arc::new(SystemClock::new()),
        ),
    );
    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "first question"
        ),
        "the file opened directly shows its messages"
    );
    let _other_rearviews_refresh = another_rearviews_refresh(cache.path());

    let quit = tick_with(
        &mut runtime,
        &mut terminal,
        vec![
            key(KeyCode::Char('x'), KeyModifiers::CONTROL),
            key(KeyCode::Char('m'), KeyModifiers::NONE),
            key(KeyCode::Char('n'), KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Char('q'), KeyModifiers::NONE),
        ],
    );
    assert!(
        matches!(quit, Tick::Continue),
        "the quit waits for the rename"
    );
    assert!(
        ticks_show(
            &mut runtime,
            &mut terminal,
            BACKGROUND_WORK_LIMIT,
            "Renaming before leaving…"
        ) && shown_text(&terminal).contains("Esc leaves now"),
        "the bar shows that leaving waits for the rename"
    );

    let second_quit = tick_with(
        &mut runtime,
        &mut terminal,
        vec![key(KeyCode::Char('q'), KeyModifiers::NONE)],
    );

    assert!(
        matches!(second_quit, Tick::Exit(Action::Quit)),
        "q, a quit key of the file opened directly, leaves while the rename waits"
    );
    assert_eq!(
        exit_report(&mut runtime),
        "Not renamed: 1 session\n",
        "the report counts the rename not carried out"
    );
}
