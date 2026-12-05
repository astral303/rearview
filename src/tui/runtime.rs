use super::app::{Action, App, AppMode, DirectFile, ListFilters, RefreshResult, TuiSearchOptions};
use super::backend::ShowAfterMove;
use super::list_change::{ChangeKind, ListChangeOutcome};
use super::supervisor::{JobMessage, JobRequest, TaskSupervisor};
use super::ui;
use crate::config::KeyBindings;
use crate::error::{AppError, Result};
use crate::history::load_meter::LoadMeter;
use crate::history::sqlite_cache::WriteErrorClass;
use crate::history::{Conversation, Environment, LoaderMessage, RefreshOptions};
use crate::tui::viewer::ToolDisplayMode;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, MouseButton, MouseEventKind,
};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::prelude::*;
use std::io::{self, BufWriter, Stderr};
use std::sync::Arc;
use std::time::Duration;

/// Frames are assembled in a buffer and reach the terminal in one write.
/// Written straight to unbuffered stderr, a frame is one write per changed
/// cell. The cursor is shown only once it has been moved to the prompt; see
/// [`ShowAfterMove`].
type TerminalBackend = ShowAfterMove<CrosstermBackend<BufWriter<Stderr>>>;

/// Holds a whole redraw of a large terminal, so even a full repaint is one
/// write.
const FRAME_BUFFER_BYTES: usize = 256 * 1024;

/// The longest a pass waits for the read or the render of the session it
/// opens before drawing the next frame. Terminal events stay unread until the
/// open ends, with the viewer or on the list.
const OPENING_REDRAW_INTERVAL: Duration = Duration::from_millis(50);

struct TerminalGuard {
    terminal: Terminal<TerminalBackend>,
}

impl TerminalGuard {
    fn new() -> Result<Self> {
        terminal::enable_raw_mode().map_err(|e| AppError::Io(io::Error::other(e)))?;

        let mut stderr = io::stderr();
        if let Err(e) = crossterm::execute!(stderr, EnterAlternateScreen, EnableMouseCapture) {
            let _ = terminal::disable_raw_mode();
            return Err(AppError::Io(io::Error::other(e)));
        }

        let backend = ShowAfterMove::new(CrosstermBackend::new(BufWriter::with_capacity(
            FRAME_BUFFER_BYTES,
            stderr,
        )));
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
                let _ = terminal::disable_raw_mode();
                let _ =
                    crossterm::execute!(io::stderr(), DisableMouseCapture, LeaveAlternateScreen);
                return Err(AppError::Io(io::Error::other(e)));
            }
        };

        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = crossterm::execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            LeaveAlternateScreen
        );
    }
}

const MAX_EVENT_BATCH: usize = 256;

struct FrameState {
    frame_area: Rect,
    viewport_height: usize,
}

impl FrameState {
    fn frame_width(&self) -> usize {
        self.frame_area.width as usize
    }
}

enum EventLoopResult<T> {
    Continue,
    Break,
    Return(T),
}

fn drain_events(wait: Duration) -> Result<Vec<Event>> {
    if !event::poll(wait).map_err(|e| AppError::Io(io::Error::other(e)))? {
        return Ok(Vec::new());
    }

    let mut events = vec![event::read().map_err(|e| AppError::Io(io::Error::other(e)))?];

    while events.len() < MAX_EVENT_BATCH
        && event::poll(Duration::ZERO).map_err(|e| AppError::Io(io::Error::other(e)))?
    {
        events.push(event::read().map_err(|e| AppError::Io(io::Error::other(e)))?);
    }

    Ok(events)
}

fn prepare_frame<B: Backend>(app: &mut App, terminal: &mut Terminal<B>) -> FrameState {
    let frame_area = terminal.get_frame().area();
    let viewport_height = frame_area.height.saturating_sub(3) as usize;

    app.check_view_resize(frame_area.width as usize);
    let viewport_height = match app.app_mode() {
        AppMode::View(state) => {
            ui::view_layout_rects(frame_area, app, state).content.height as usize
        }
        AppMode::List => viewport_height,
    };

    FrameState {
        frame_area,
        viewport_height,
    }
}

fn draw_frame<B: Backend>(app: &App, terminal: &mut Terminal<B>) -> Result<()> {
    terminal
        .draw(|frame| ui::render(frame, app))
        .map_err(|error| AppError::Io(io::Error::other(error.to_string())))?;
    Ok(())
}

fn handle_events<F>(
    app: &mut App,
    frame_state: &FrameState,
    events: Vec<Event>,
    allow_list_click_enter: bool,
    mut on_action: F,
) -> EventLoopResult<Option<Action>>
where
    F: FnMut(&mut App, Action) -> EventLoopResult<Option<Action>>,
{
    for ev in events {
        let key = match ev {
            Event::Key(k) if k.kind == KeyEventKind::Press => k,
            Event::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollDown => {
                        app.scroll_mouse(3, frame_state.viewport_height);
                    }
                    MouseEventKind::ScrollUp => {
                        app.scroll_mouse(-3, frame_state.viewport_height);
                    }
                    MouseEventKind::Down(MouseButton::Left) if app.is_actions_menu_open() => {
                        if let Some(action) =
                            app.handle_actions_menu_click(m.column, m.row, frame_state.frame_area)
                        {
                            match on_action(app, action) {
                                EventLoopResult::Continue => {}
                                EventLoopResult::Break => return EventLoopResult::Break,
                                EventLoopResult::Return(action) => {
                                    return EventLoopResult::Return(action);
                                }
                            }
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if app.handle_view_click(m.row, frame_state.frame_area) {
                            return EventLoopResult::Break;
                        }
                        if allow_list_click_enter
                            && app.open_clicked_row(m.row, frame_state.frame_area)
                        {
                            return EventLoopResult::Break;
                        }
                    }
                    MouseEventKind::Moved => {
                        app.handle_view_mouse_move(m.row, frame_state.frame_area);
                    }
                    _ => {}
                }
                continue;
            }
            _ => continue,
        };

        if let Some(action) = app.handle_key(key.code, key.modifiers, frame_state.viewport_height) {
            match on_action(app, action) {
                EventLoopResult::Continue => {}
                EventLoopResult::Break => return EventLoopResult::Break,
                EventLoopResult::Return(action) => return EventLoopResult::Return(action),
            }
        }
        // The frame drawn next shows the list as opening; the load runs after it.
        if app.is_opening() {
            return EventLoopResult::Break;
        }
    }
    EventLoopResult::Continue
}

/// The end of one pass of the event loop.
pub(crate) enum Tick {
    Continue,
    /// Leave the TUI with this action.
    Exit(Action),
}

/// The TUI's event loop body: the background jobs' messages, the timed
/// checks, the next job, one frame, the pending open or viewer refresh, then
/// the terminal events of one poll. [`run_with_loader`] and
/// [`run_single_file`] run it against the terminal; a test runs it against a
/// test backend with events of its own.
pub(crate) struct Runtime {
    app: App,
    supervisor: TaskSupervisor,
    refresh_options: RefreshOptions,
    held_exit: Option<HeldExit>,
}

/// The exit the user chose while confirmed renames or deletes had yet to
/// run, held until they have run.
struct HeldExit {
    action: Action,
    /// The report line of each rename or delete that failed while the exit
    /// was held
    failures: Vec<String>,
}

impl Runtime {
    /// The list, filled by the launch, which reads sessions with
    /// `refresh_options` and records its reads in `load_meter`, in
    /// `environment`. `Ctrl+R` refreshes it with the same options.
    pub(crate) fn listing(
        app: App,
        environment: Environment,
        load_meter: Arc<LoadMeter>,
        refresh_options: RefreshOptions,
    ) -> Self {
        let mut supervisor = TaskSupervisor::start(environment, load_meter);
        supervisor.launch(refresh_options);
        Self::over(app, supervisor, refresh_options)
    }

    /// A file opened directly, in `environment`.
    pub(crate) fn single_file(app: App, environment: Environment) -> Self {
        Self::over(
            app,
            TaskSupervisor::start(environment, Arc::default()),
            RefreshOptions::default(),
        )
    }

    fn over(app: App, supervisor: TaskSupervisor, refresh_options: RefreshOptions) -> Self {
        Self {
            app,
            supervisor,
            refresh_options,
            held_exit: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn app(&self) -> &App {
        &self.app
    }

    #[cfg(test)]
    pub(crate) fn app_mut(&mut self) -> &mut App {
        &mut self.app
    }

    /// One pass of the event loop, drawing on `terminal`. `poll` returns the
    /// terminal events that arrive within the time it is given. The pass
    /// that leaves the TUI, with an action or an error, shuts the background
    /// worker down and stops the running request of each of the app's
    /// worker threads.
    ///
    /// An exit chosen while confirmed renames or deletes have yet to run is
    /// held until they have run, in order; meanwhile the terminal's keys are
    /// ignored but for the quit keys of the screen on show
    /// ([`App::is_quit_key`]), which leave at once with the held action.
    pub(crate) fn tick<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        poll: &mut dyn FnMut(Duration) -> Result<Vec<Event>>,
    ) -> Result<Tick> {
        let tick = self.run_one_pass(terminal, poll);
        if !matches!(tick, Ok(Tick::Continue)) {
            self.supervisor.shutdown();
            self.app.stop_background_work();
        }
        tick
    }

    fn run_one_pass<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        poll: &mut dyn FnMut(Duration) -> Result<Vec<Event>>,
    ) -> Result<Tick> {
        self.receive_job_messages()?;
        self.app.apply_finished_refresh();
        self.app.set_cache_wait(self.supervisor.waiting_for());
        self.app.check_awaited_refresh();
        self.app.check_failed_refreshes();
        self.start_next_job();
        if !self.has_unfinished_changes()
            && let Some(held) = &self.held_exit
        {
            return Ok(Tick::Exit(held.action.clone()));
        }

        let frame_state = prepare_frame(&mut self.app, terminal);
        self.app
            .receive_view_render(frame_state.viewport_height, Duration::ZERO);
        self.app.receive_search_results();
        self.app.update_selected_counts();
        self.app.send_due_view_search();
        self.app
            .receive_view_search_results(frame_state.viewport_height, Duration::ZERO);
        self.app.receive_fork_read();
        self.app.note_open_session_update();
        draw_frame(&self.app, terminal)?;
        if self.app.complete_pending_open(
            frame_state.frame_width(),
            frame_state.viewport_height,
            OPENING_REDRAW_INTERVAL,
        ) || self.app.complete_pending_view_refresh(Duration::ZERO)
        {
            return Ok(Tick::Continue);
        }

        let events = poll(self.poll_timeout())?;
        if let Some(held) = &self.held_exit {
            let leaves_at_once = events.iter().any(|event| {
                matches!(event, Event::Key(key)
                    if key.kind == KeyEventKind::Press
                        && self.app.is_quit_key(key.code, key.modifiers))
            });
            return Ok(if leaves_at_once {
                Tick::Exit(held.action.clone())
            } else {
                Tick::Continue
            });
        }
        Ok(match self.handle_events(&frame_state, events) {
            EventLoopResult::Return(Some(action)) => self.begin_exit(action),
            EventLoopResult::Continue | EventLoopResult::Break | EventLoopResult::Return(None) => {
                Tick::Continue
            }
        })
    }

    /// Leave with `action` at once while every confirmed rename and delete
    /// has run; otherwise hold it until they have, showing that leaving
    /// waits (see [`App::hold_exit`]). Refuse an action on a session being
    /// deleted.
    fn begin_exit(&mut self, action: Action) -> Tick {
        if self.app.acts_on_session_being_deleted(&action) {
            self.app.report_session_being_deleted();
            return Tick::Continue;
        }
        if !self.has_unfinished_changes() {
            return Tick::Exit(action);
        }
        self.app.hold_exit();
        self.held_exit = Some(HeldExit {
            action,
            failures: Vec::new(),
        });
        Tick::Continue
    }

    /// Hand the app every message the running job has sent.
    /// Fails with the launch's fatal error, when the finished launch didn't
    /// find any session, when a refresh found the cache's drive low on space,
    /// or when the first read of the file opened directly fails.
    fn receive_job_messages(&mut self) -> Result<()> {
        while let Some(job_message) = self.supervisor.next_message() {
            match job_message {
                JobMessage::Launch(message) => self.receive_launch_message(message)?,
                JobMessage::Refresh(outcome) => self.receive_refresh(outcome)?,
                JobMessage::Change(outcome) => self.receive_change(outcome),
                JobMessage::DirectFile(read) => self.app.finish_direct_file_read(read)?,
            }
        }
        Ok(())
    }

    /// Hand the app the outcome of the rename or delete that finished; record
    /// its failure while an exit is held.
    fn receive_change(&mut self, outcome: ListChangeOutcome) {
        if let Some(held) = &mut self.held_exit
            && let Some(failure) = outcome.failure_report()
        {
            held.failures.push(failure);
        }
        self.app.finish_list_change(outcome);
    }

    /// The kind of each confirmed rename or delete that has yet to finish:
    /// the one running, then those queued.
    fn unfinished_changes(&self) -> impl Iterator<Item = ChangeKind> + '_ {
        self.supervisor
            .running_change()
            .into_iter()
            .chain(self.app.queued_list_changes())
    }

    fn has_unfinished_changes(&self) -> bool {
        self.unfinished_changes().next().is_some()
    }

    /// Write to `out` what leaving the TUI left undone: the line of each
    /// rename or delete that failed while the exit was held, then the count
    /// of those not carried out, `Not deleted: 2 sessions`. A running change
    /// counts as not carried out unless it has already succeeded: the
    /// process can end it part way. Writes nothing when every change ran.
    pub(crate) fn write_exit_report(&mut self, out: &mut impl io::Write) -> io::Result<()> {
        for failure in self.held_exit.iter().flat_map(|held| &held.failures) {
            writeln!(out, "{failure}")?;
        }
        let ended_at_exit = match self.supervisor.next_message() {
            Some(JobMessage::Change(outcome)) if !outcome.succeeded() => Some(outcome.kind()),
            _ => None,
        };
        let unfinished: Vec<ChangeKind> = self.unfinished_changes().chain(ended_at_exit).collect();
        for (kind, label) in [
            (ChangeKind::Delete, "Not deleted"),
            (ChangeKind::Rename, "Not renamed"),
        ] {
            match unfinished.iter().filter(|&&each| each == kind).count() {
                0 => {}
                1 => writeln!(out, "{label}: 1 session")?,
                count => writeln!(out, "{label}: {count} sessions")?,
            }
        }
        Ok(())
    }

    /// The action the TUI exited with, `exit`, and the rows the list holds,
    /// once the supervisor's drop waited for the free-space checks begun
    /// before the exit. Fails with the low-space error once a write found
    /// the cache's drive low on space, whatever the exit: rearview then
    /// deletes the cache and stops (see [`crate::finish_command`]). Fails
    /// the same way, without a deletion, once the drive didn't have room
    /// for a deleted cache.
    pub(crate) fn finish(self, exit: Result<Action>) -> Result<(Action, Vec<Conversation>)> {
        let Self {
            app, supervisor, ..
        } = self;
        let base = supervisor.cache_base().clone();
        drop(supervisor);
        let conversations = app.into_conversations();
        if let Some(error) = base.low_space().error() {
            return Err(error);
        }
        exit.map(|action| (action, conversations))
    }

    /// Apply one message of the launch. Fails with the launch's fatal error,
    /// or when the finished launch didn't find any session.
    fn receive_launch_message(&mut self, message: LoaderMessage) -> Result<()> {
        match message {
            LoaderMessage::Fatal(error) => return Err(error),
            LoaderMessage::ProviderError => {}
            LoaderMessage::Batch(conversations) => {
                self.app.append_conversations(conversations);
            }
            LoaderMessage::Progress(progress) => self.app.report_load_progress(progress),
            LoaderMessage::Ignored(term) => self.app.add_active_filter(term),
            LoaderMessage::SkippedSessions(sessions) => {
                self.app.add_skipped_sessions(sessions);
            }
            LoaderMessage::Listed => self.app.mark_launch_listed(),
            LoaderMessage::Changes(changes) => self.app.add_launch_changes(changes),
            LoaderMessage::CacheWritesStopped(stale) => {
                self.app.refresh_what_the_launch_could_not_cache(stale);
            }
            LoaderMessage::Done => finish_loading(&mut self.app)?,
        }
        Ok(())
    }

    /// Hand a finished refresh to the app. Fails when the refresh found the
    /// cache's drive low on space: rearview stops.
    fn receive_refresh(&mut self, outcome: RefreshResult) -> Result<()> {
        match outcome {
            Err(failure) if WriteErrorClass::of(&failure.error) == WriteErrorClass::LowSpace => {
                Err(failure.error)
            }
            outcome => {
                self.app.finish_refresh(outcome);
                Ok(())
            }
        }
    }

    /// Hand the worker its next job once it doesn't run one: a confirmed rename or
    /// delete first, then, unless an exit is held, the read of a file opened
    /// directly, then a requested list refresh, then the sessions waiting
    /// for a refresh. A list refresh also waits until the list applies every
    /// finished refresh: it compares discovery against the rows the user
    /// sees. A session refresh does not wait for that.
    fn start_next_job(&mut self) {
        if !self.supervisor.can_take_job() {
            return;
        }
        if let Some(change) = self.app.begin_list_change() {
            self.supervisor.start_job(JobRequest::Change(change));
            return;
        }
        if self.held_exit.is_some() {
            return;
        }
        let request = if let Some(path) = self.app.begin_direct_file_read() {
            JobRequest::DirectFile {
                path,
                show_last: self.refresh_options.show_last,
            }
        } else if let Some(known) = self.app.begin_requested_refresh() {
            JobRequest::list_refresh(known, self.refresh_options)
        } else if let Some(sessions) = self.app.begin_session_refresh() {
            JobRequest::session_refresh(sessions)
        } else {
            return;
        };
        self.supervisor.start_job(request);
    }

    /// The longest the next poll waits for input: briefly while work runs in
    /// the background, until the next timed redraw otherwise.
    fn poll_timeout(&self) -> Duration {
        if self.app.is_loading()
            || self.supervisor.is_running_a_job()
            || self.app.is_reading_fork()
            || self.app.is_reading_search_texts()
            || self.app.is_reading_open_session()
        {
            Duration::from_millis(50)
        } else if self.app.has_search_work_in_flight()
            || self.app.is_view_search_pending()
            || self.app.is_view_render_pending()
            || self.app.is_tail_waiting_for_conversation()
        {
            Duration::from_millis(8)
        } else {
            self.app.idle_wait()
        }
    }

    fn handle_events(
        &mut self,
        frame_state: &FrameState,
        events: Vec<Event>,
    ) -> EventLoopResult<Option<Action>> {
        if self.app.is_single_file_mode() {
            return handle_events(
                &mut self.app,
                frame_state,
                events,
                false,
                |_, action| match action {
                    Action::Quit => EventLoopResult::Return(Some(Action::Quit)),
                    _ => EventLoopResult::Continue,
                },
            );
        }
        handle_events(
            &mut self.app,
            frame_state,
            events,
            true,
            |app, action| match action {
                Action::Refresh => {
                    app.request_list_refresh();
                    EventLoopResult::Continue
                }
                Action::Delete(ref path) => {
                    app.request_delete(path);
                    EventLoopResult::Continue
                }
                _ => EventLoopResult::Return(Some(action)),
            },
        )
    }
}

/// Show `app`'s loaded list; fails when it doesn't hold any session.
fn finish_loading(app: &mut App) -> Result<()> {
    app.finish_loading();
    if app.conversations().is_empty() {
        return Err(AppError::NoHistoryFound("selected scope".to_string()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn run_with_loader(
    load_meter: Arc<LoadMeter>,
    refresh_options: RefreshOptions,
    tool_display: ToolDisplayMode,
    show_thinking: bool,
    keys: KeyBindings,
    scope: ListFilters,
    search_options: TuiSearchOptions,
    active_filters: Vec<crate::history::FilterTerm>,
    environment: Environment,
) -> Result<(Action, Vec<Conversation>)> {
    let mut guard = TerminalGuard::new()?;
    let mut app = App::new_loading_with_options(
        tool_display,
        show_thinking,
        keys,
        scope,
        search_options,
        environment.clone(),
    );
    app.set_active_filters(active_filters);
    app.set_show_last(refresh_options.show_last);
    app.set_list_window(refresh_options.time);
    let mut runtime = Runtime::listing(app, environment, load_meter, refresh_options);
    let exit = run_until_exit(&mut runtime, &mut guard);
    // Restore the terminal before the exit report and before the runtime
    // waits for its free-space checks.
    drop(guard);
    let _ = runtime.write_exit_report(&mut io::stderr());
    runtime.finish(exit)
}

fn run_until_exit(runtime: &mut Runtime, guard: &mut TerminalGuard) -> Result<Action> {
    loop {
        if let Tick::Exit(action) = runtime.tick(&mut guard.terminal, &mut drain_events)? {
            return Ok(action);
        }
    }
}

#[cfg(test)]
mod tests;

/// The TUI viewing `file`. Fails once the terminal is restored when the
/// background worker cannot read the file, as for a file no format
/// recognises.
pub fn run_single_file(
    file: DirectFile,
    tool_display: ToolDisplayMode,
    show_thinking: bool,
    keys: KeyBindings,
    environment: Environment,
) -> Result<()> {
    let mut guard = TerminalGuard::new()?;
    let app = App::new_single_file(file, tool_display, show_thinking, keys, environment.clone());
    let mut runtime = Runtime::single_file(app, environment);
    let exit = run_until_exit(&mut runtime, &mut guard);
    // Restore the terminal before the exit report and before the runtime
    // waits for its free-space checks.
    drop(guard);
    let _ = runtime.write_exit_report(&mut io::stderr());
    drop(runtime);
    exit.map(|_| ())
}
