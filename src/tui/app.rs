use crate::clock::{Clock, Moment};
use crate::config::KeyBindings;
use crate::history::{
    Conversation, DrawingThread, Environment, ExcludedProjects, FilterTerm, InteractiveCache,
    LoadProgress, SkippedSessions, Workspace,
};
use crate::search::{self, SearchableConversation, SessionsWithoutTexts};
#[cfg(test)]
use crate::semantic::types::{SemanticExplanation, SemanticScoreBreakdown};
use crate::time_filter::TimeFilter;
use crate::tui::export::{ClipboardDestination, copy_to_system_clipboard};
#[cfg(test)]
use crate::tui::semantic_worker::{SemanticSearchMessage, SemanticWorkerCommand};
#[cfg(test)]
use crate::tui::ui;
use crate::tui::viewer::ToolDisplayMode;
#[cfg(test)]
use crate::tui::viewer::ToolOutputId;
#[cfg(test)]
use chrono::Local;
use chrono::NaiveDate;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

mod actions_state;
mod availability;
mod bar_status;
mod call_part_focus;
mod dialog_state;
mod exact_literal;
mod input_controller;
mod latest_request;
mod list_lines;
mod list_state;
mod refresh_state;
mod request_generation;
mod search_state;
mod search_worker;
mod session_store;
mod stop_counts;
mod text_block_focus;
mod types;
mod view_state;
mod viewer_render;
mod viewer_search;
mod worker_thread;
pub use availability::{ActionAvailability, UserAction};
pub use bar_status::BarStatus;
pub(crate) use bar_status::LOADING_SESSION_LABEL;
#[cfg(test)]
pub(crate) use bar_status::{ANOTHER_REBUILD_LABEL, ANOTHER_REFRESH_LABEL};
pub(crate) use input_controller::HELP_KEY;
pub use list_lines::{RowCounts, RowLine};
pub(crate) use refresh_state::SessionRefresh;
#[allow(unused_imports)]
use search_state::{SemanticSearchState, SessionIdQuery};
#[allow(unused_imports)]
use search_worker::{
    ResultLines, SearchCommand, SearchCommands, SearchResponse, SearchWorker, TextsHeld,
    spawn_search_worker,
};
pub(crate) use session_store::{RefreshFailure, RefreshResult};
#[allow(unused_imports)]
pub use types::{
    Action, AppMode, CopyIdentity, CountHighlight, DialogMode, DirectFile, Focus, HeaderRow,
    KeptPosition, LIST_LINES_PER_ITEM, ListScope, ListSearchMode, LoadingState, OpenSessionStatus,
    PassageLine, PassageStart, PendingRender, PendingViewSearch, RowsRead, SemanticProgress,
    SemanticResultKind, SemanticResultMetadata, StopPosition, StopReveal, StopsArrival,
    TextBlockFocus, TuiSearchOptions, ViewSearchMode, ViewSpot, ViewState, ViewStop, ViewStops,
    list_lines_per_item,
};

/// App state
pub struct App {
    /// All loaded conversations
    conversations: Vec<Conversation>,
    /// The conversations as the search and semantic workers read them, in
    /// list order. Rows are shared, so a refresh rebuilds this from the
    /// unchanged rows without copying them.
    conversations_snapshot: Arc<Vec<Arc<Conversation>>>,
    /// Version of the semantic corpus snapshot
    semantic_corpus_version: u64,
    /// Version of the semantic scope snapshot
    semantic_scope_version: u64,
    /// Last corpus version sent to the semantic worker
    semantic_sent_corpus_version: u64,
    /// Last scope signature sent to the semantic worker
    semantic_sent_scope_signature: Option<(u64, Arc<Vec<usize>>)>,
    /// Precomputed search data
    searchable: Vec<SearchableConversation>,
    /// Indices into conversations, sorted by current score
    filtered: Vec<usize>,
    /// Currently selected index into filtered (None if no results)
    selected: Option<usize>,
    /// Current search query
    query: String,
    /// Cursor position in query (character index, not byte)
    cursor_pos: usize,
    /// Loading state
    loading_state: LoadingState,
    /// Current dialog overlay (confirm, menu)
    dialog_mode: DialogMode,
    /// Main app mode (list or view)
    app_mode: AppMode,
    /// Status message with timestamp for auto-clear
    status_message: Option<(String, Moment)>,
    is_status_cleared_at_load_end: bool,
    /// Persistent view setting: tool display mode
    tool_display: ToolDisplayMode,
    /// Persistent view setting: whether to show thinking blocks
    show_thinking: bool,
    /// Persistent view setting: whether to show timing information
    show_timing: bool,
    /// Whether the app is running in single file mode (direct input, no list)
    single_file_mode: bool,
    /// In single-file mode, the background worker's read of the opened file
    /// while it is asked for or runs
    direct_file_read: Option<DirectFileJob>,
    /// The entries of the file opened directly outside every provider's
    /// session roots, as the background worker last parsed them, for exports
    opened_file_entries: Option<crate::history::DisplayEntries>,
    /// In single-file mode, the file's path as the user typed it. The view's
    /// `conversation_path` holds the path the cache finds the file by.
    opened_file_typed_path: Option<PathBuf>,
    /// Configurable keybindings
    keys: KeyBindings,
    /// Whether workspace filter is active (only show current project's conversations)
    workspace_filter: bool,
    /// `None` when the current directory could not be read, which disables the
    /// workspace filter
    workspace: Option<Workspace>,
    /// Projects hidden from the list and its search results
    excluded_projects: ExcludedProjects,
    /// Channel to send commands to the background search worker
    search_tx: SearchCommands,
    /// Channel to receive results from the background search worker
    search_rx: mpsc::Receiver<SearchResponse>,
    /// The search worker's thread, joined once `search_rx` disconnects: its
    /// panic resumes on the drawing thread
    search_thread: worker_thread::WorkerThread,
    /// The lines the search worker found after its results
    search_lines_rx: mpsc::Receiver<search_worker::FoundLine>,
    /// The search worker's count of sessions without texts held, whenever it
    /// may have changed
    texts_held_rx: mpsc::Receiver<TextsHeld>,
    /// The sessions the list's search reads without their texts, their first
    /// read running or failed, as the worker last counted them
    texts_held: TextsHeld,
    /// The `UpdateData` commands sent to the search worker
    search_data_sent: u64,
    search_generation: request_generation::RequestGeneration,
    /// When the search in flight on the worker thread was dispatched; `None`
    /// once its results are on screen
    search_started_at: Option<Moment>,
    /// The trimmed query the search in flight or the results on screen
    /// answer; `None` once they are stale
    dispatched_query: Option<String>,
    /// The trimmed query the results on screen answer, which the live query
    /// runs ahead of while a search is in flight; `None` for the unfiltered
    /// list
    shown_results_query: Option<String>,
    /// True when the results on screen are the final answer to
    /// `shown_results_query`; false while they are a semantic search's
    /// lexical placeholder or a previous mode's results
    shown_results_settled: bool,
    /// Current list search mode
    list_search_mode: ListSearchMode,
    /// Semantic TUI state
    semantic_search: SemanticSearchState,
    /// Cached lexical evidence produced outside the render path
    lexical_evidence: HashMap<usize, search::LexicalEvidence>,
    /// The lines under the lexical results, and the selected one's counts
    row_lines: list_lines::RowLines,
    /// The viewer's search thread, started by the first viewer search
    viewer_search: Option<viewer_search::ViewerSearchWorker>,
    /// The `viewer-render` thread, started by the first render request of
    /// any kind; it serves every session opened later
    viewer_render: Option<viewer_render::ViewerRenderWorker>,
    /// `None` while the query is ordinary text
    session_id_query: Option<SessionIdQuery>,
    /// The session open (`Enter`) or a row click selected, until the viewer
    /// shows it; the list shows as opening meanwhile
    pending_open: Option<PendingOpen>,
    /// The open session's refresh finished: the viewer shows it once the
    /// read of its copy lands, or the file opened directly as parsed on the
    /// next frame
    pending_view_reload: Option<view_state::PendingReload>,
    /// A copy or export asked for while the open session's refresh was
    /// pending, run once the refresh finishes
    deferred_copy: Option<view_state::DeferredCopy>,
    /// Confirmed renames and deletes in the order confirmed, each until the
    /// background worker receives it
    list_changes: std::collections::VecDeque<super::list_change::ListChange>,
    /// The sessions whose confirmed delete is queued or running
    deleting: list_state::DeletingSessions,
    /// When the user chose to leave while confirmed renames or deletes had
    /// yet to run; the bar then shows that leaving waits for them
    exit_held_since: Option<Moment>,
    /// The load filters that narrowed this list, named for the user: the
    /// ones it launched with, then the terms the last load or refresh
    /// reported
    active_filters: Vec<FilterTerm>,
    /// How many of `active_filters` the list launched with
    launch_filter_count: usize,
    /// One term per agent with loaded sessions missing earlier turns, counted
    /// again whenever the rows change
    missing_earlier_turns: Vec<FilterTerm>,
    /// The sessions a refresh skips until their fingerprint changes
    skipped_sessions: SkippedSessions,
    /// Each listed session's pending refresh, and the refreshes' outcomes
    /// until the list applies them
    store: session_store::SessionStore,
    /// The other rearview the running load or background job waits for;
    /// `None` while neither waits.
    cache_wait: Option<crate::history::OtherRearview>,
    /// True once the launch has sent `Listed`.
    is_launch_listed: bool,
    /// The storages, session cache and clock this TUI reads. The drawing
    /// thread reads the session cache only through
    /// [`Self::interactive_cache`].
    environment: Environment,
    /// Marks the thread the app runs on, the drawing thread, so the waiting
    /// session cache reader, refresh ownership and cache writers refuse it in
    /// debug builds.
    _drawing_thread: DrawingThread,
    /// True when rows preview their last messages (`--last`), as the load
    /// built them; a session read again or opened by ID gets the same preview
    show_last: bool,
    /// The time window the list loaded under: a session new to the list joins
    /// it only with a message inside the window
    list_window: TimeFilter,
    /// The session the selection stays on while the rows change
    selection_anchor: Option<list_state::SelectionAnchor>,
    /// The clipboard that copy keys and clipboard export write to.
    clipboard_writer: ClipboardWriter,
    /// A provider's `fork` declaration when it is known without reading:
    /// [`SessionProvider::fork_if_known`](crate::history::provider::SessionProvider::fork_if_known)
    /// outside tests.
    fork_if_known: fn(crate::history::Source) -> Option<bool>,
    /// The `fork` declaration the actions menu shows as loading, read on a
    /// background thread.
    fork_read: Option<ForkRead>,
}

/// A `fork` declaration read on a background thread for the actions menu.
struct ForkRead {
    source: crate::history::Source,
    is_capable: mpsc::Receiver<bool>,
}

/// [`SessionProvider::fork_if_known`](crate::history::provider::SessionProvider::fork_if_known)
/// for `source`, as the flag the actions menu reads.
fn known_fork(source: crate::history::Source) -> Option<bool> {
    source
        .provider()
        .fork_if_known()
        .map(|fork| fork.is_capable())
}

/// The session a pending open names, by identity: a refresh may move its row
/// before the open runs.
struct PendingOpen {
    path: PathBuf,
    source: crate::history::Source,
    /// When the open was asked for: the status's seconds count from then.
    since: Moment,
    /// `None` opens the viewer at its top without a search.
    carried: Option<view_state::CarriedQuery>,
    stage: OpenStage,
}

/// The step a pending open is at. The list shows until the viewer's rows
/// arrive.
enum OpenStage {
    /// The read of the row's copy starts on the next pass.
    Requested,
    /// The viewer's read of the row's copy runs on `viewer-read`.
    Reading(view_state::ViewerRead<view_state::RowRead>),
    /// The viewer's state, from the read, without rows, while
    /// `viewer-render` renders them.
    Rendering(Box<ViewState>),
}

impl PendingOpen {
    /// The viewer's state while `viewer-render` renders its rows.
    fn opening_view(&self) -> Option<&ViewState> {
        match &self.stage {
            OpenStage::Rendering(state) => Some(state),
            OpenStage::Requested | OpenStage::Reading(_) => None,
        }
    }

    fn opening_view_mut(&mut self) -> Option<&mut ViewState> {
        match &mut self.stage {
            OpenStage::Rendering(state) => Some(state),
            OpenStage::Requested | OpenStage::Reading(_) => None,
        }
    }
}

type ClipboardWriter = fn(&str) -> Result<ClipboardDestination, String>;

/// The background worker's read of a file opened directly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirectFileJob {
    /// Asked for; the worker has not received it yet.
    Requested,
    Running,
}

const SPINNER_DELAY: Duration = Duration::from_millis(100);
const SPINNER_FRAME: Duration = Duration::from_millis(80);
const SPINNER_GLYPHS: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
/// In the list's bottom bar while a session opens.
const OPENING_LABEL: &str = "Opening…";
/// In the bottom bar while leaving waits for renames alone.
const RENAMING_ACTIVITY: &str = "Renaming";
/// After the bottom bar's activity while leaving waits for it.
const LEAVE_NOW_HINT: &str = "Esc leaves now";
/// Beside the spinner while a search runs.
const SEARCHING_LABEL: &str = "searching";
/// In the viewer's mode cell while the rows shown are rendered again.
const RENDERING_LABEL: &str = "rendering";
/// In the viewer's mode cell while the cached copy it shows waits for the
/// session's refresh.
const UPDATING_LABEL: &str = "updating";
/// In the viewer's mode cell while a file opened directly, already shown, is
/// read again: after `Ctrl+R`, or while its session refresh runs.
const REFRESHING_LABEL: &str = "refreshing";

/// The status of work running for `elapsed`, labelled `label`: none before
/// `SPINNER_DELAY`, then a spinner glyph and the label and, from one second
/// on, the whole seconds it has run (`⠋ searching 1s`).
fn spinner_status(label: &str, elapsed: Duration) -> Option<String> {
    spinner_status_counting(label, elapsed, elapsed)
}

/// The bottom bar's activity while `count` sessions are being deleted:
/// `Deleting` for one, `Deleting 3 sessions` for several.
fn deleting_activity(count: usize) -> String {
    match count {
        1 => "Deleting".to_owned(),
        count => format!("Deleting {count} sessions"),
    }
}

/// [`spinner_status`] for work running for `elapsed`, showing the whole
/// seconds of `counted` in place of `elapsed`'s.
fn spinner_status_counting(label: &str, elapsed: Duration, counted: Duration) -> Option<String> {
    let glyph = spinner_glyph(elapsed)?;
    Some(match counted.as_secs() {
        0 => format!("{glyph} {label}"),
        seconds => format!("{glyph} {label} {seconds}s"),
    })
}

/// The spinner's glyph for work running for `elapsed`: none before
/// `SPINNER_DELAY`, then the next glyph every `SPINNER_FRAME`.
fn spinner_glyph(elapsed: Duration) -> Option<char> {
    if elapsed < SPINNER_DELAY {
        return None;
    }
    let frame = (elapsed.as_millis() / SPINNER_FRAME.as_millis()) as usize;
    Some(SPINNER_GLYPHS[frame % SPINNER_GLYPHS.len()])
}

struct AppParts {
    conversations: Vec<Conversation>,
    conversations_snapshot: Arc<Vec<Arc<Conversation>>>,
    searchable: Vec<SearchableConversation>,
    filtered: Vec<usize>,
    loading_state: LoadingState,
    app_mode: AppMode,
    tool_display: ToolDisplayMode,
    show_thinking: bool,
    single_file_mode: bool,
    keys: KeyBindings,
    workspace_filter: bool,
    workspace: Option<Workspace>,
    excluded_projects: ExcludedProjects,
    search_worker: SearchWorker,
    list_search_mode: ListSearchMode,
    semantic_search: SemanticSearchState,
    environment: Environment,
}

impl App {
    fn from_parts(parts: AppParts) -> Self {
        let missing_earlier_turns =
            crate::history::missing_earlier_turns_terms(&parts.conversations);
        Self {
            conversations_snapshot: parts.conversations_snapshot,
            semantic_corpus_version: 1,
            semantic_scope_version: 0,
            semantic_sent_corpus_version: 0,
            semantic_sent_scope_signature: None,
            conversations: parts.conversations,
            searchable: parts.searchable,
            filtered: parts.filtered,
            selected: None,
            query: String::new(),
            cursor_pos: 0,
            loading_state: parts.loading_state,
            dialog_mode: DialogMode::None,
            app_mode: parts.app_mode,
            status_message: None,
            is_status_cleared_at_load_end: false,
            tool_display: parts.tool_display,
            show_thinking: parts.show_thinking,
            show_timing: false,
            single_file_mode: parts.single_file_mode,
            direct_file_read: None,
            opened_file_entries: None,
            opened_file_typed_path: None,
            keys: parts.keys,
            workspace_filter: parts.workspace_filter,
            workspace: parts.workspace,
            excluded_projects: parts.excluded_projects,
            search_tx: parts.search_worker.commands,
            search_rx: parts.search_worker.results,
            search_thread: parts.search_worker.thread,
            search_lines_rx: parts.search_worker.lines,
            texts_held_rx: parts.search_worker.texts_held,
            texts_held: TextsHeld {
                updates_applied: 0,
                sessions_without_texts: SessionsWithoutTexts::default(),
                sessions_updating: 0,
            },
            search_data_sent: 0,
            search_generation: parts.search_worker.generation,
            search_started_at: None,
            dispatched_query: None,
            shown_results_query: None,
            shown_results_settled: false,
            list_search_mode: parts.list_search_mode,
            semantic_search: parts.semantic_search,
            lexical_evidence: HashMap::new(),
            row_lines: list_lines::RowLines::default(),
            viewer_search: None,
            viewer_render: None,
            session_id_query: None,
            pending_open: None,
            pending_view_reload: None,
            deferred_copy: None,
            list_changes: std::collections::VecDeque::new(),
            deleting: list_state::DeletingSessions::default(),
            exit_held_since: None,
            active_filters: Vec::new(),
            launch_filter_count: 0,
            missing_earlier_turns,
            skipped_sessions: SkippedSessions::default(),
            store: if parts.single_file_mode {
                session_store::SessionStore::for_a_file_opened_directly()
            } else {
                session_store::SessionStore::default()
            },
            cache_wait: None,
            is_launch_listed: false,
            environment: parts.environment,
            _drawing_thread: DrawingThread::mark_this_thread(),
            show_last: false,
            list_window: TimeFilter::default(),
            selection_anchor: None,
            clipboard_writer: copy_to_system_clipboard,
            fork_if_known: known_fork,
            fork_read: None,
        }
    }

    /// The session cache as the TUI reads it while it draws: on the drawing
    /// thread, and on the viewer's read threads.
    fn interactive_cache(&self) -> InteractiveCache {
        InteractiveCache::at(self.environment.cache_base().clone())
    }

    /// Copy `text`, reporting the outcome as a status message that names
    /// `subject` — "Path copied to clipboard", and so on.
    fn copy_to_clipboard(&mut self, subject: &str, text: &str) {
        let outcome = match (self.clipboard_writer)(text) {
            Ok(ClipboardDestination::System) => format!("{subject} copied to clipboard"),
            Ok(ClipboardDestination::Terminal) => format!("{subject} sent to terminal clipboard"),
            Err(error) => error,
        };
        self.set_status(outcome);
    }

    fn set_status(&mut self, message: String) {
        self.status_message = Some((message, self.environment.clock().now()));
        self.is_status_cleared_at_load_end = false;
    }

    /// Show `message` until the list's load ends or the status expires.
    fn set_status_until_loaded(&mut self, message: &str) {
        self.set_status(message.to_owned());
        self.is_status_cleared_at_load_end = true;
    }

    fn clear_status_set_until_loaded(&mut self) {
        if self.is_status_cleared_at_load_end {
            self.status_message = None;
            self.is_status_cleared_at_load_end = false;
        }
    }

    fn conversation_snapshot(conversations: &[Conversation]) -> Arc<Vec<Arc<Conversation>>> {
        Arc::new(conversations.iter().cloned().map(Arc::new).collect())
    }

    fn list_search_mode_from_options(search_options: TuiSearchOptions) -> ListSearchMode {
        search_options.default_mode
    }

    fn semantic_search_state(available: bool) -> SemanticSearchState {
        let mut state = SemanticSearchState::default();
        state.available = available;
        state
    }

    /// Create a new app with all conversations pre-loaded, reading
    /// `environment`
    #[allow(dead_code)]
    pub fn new_with_options(
        conversations: Vec<Conversation>,
        tool_display: ToolDisplayMode,
        show_thinking: bool,
        keys: KeyBindings,
        exclude_projects: Vec<String>,
        search_options: TuiSearchOptions,
        environment: Environment,
    ) -> Self {
        let searchable = search::precompute_search_text(&conversations);
        let excluded_projects = exclude_projects.into_iter().collect();
        let filtered = list_state::filter_conversation_indices(
            0..conversations.len(),
            &conversations,
            &excluded_projects,
            false,
            None,
        );
        let search_worker = spawn_search_worker(environment.clock().clone());
        let conversations_snapshot = Self::conversation_snapshot(&conversations);

        let mut app = Self::from_parts(AppParts {
            conversations_snapshot,
            conversations,
            searchable,
            filtered,
            loading_state: LoadingState::Ready,
            app_mode: AppMode::List,
            tool_display,
            show_thinking,
            single_file_mode: false,
            keys,
            workspace_filter: false,
            workspace: None,
            excluded_projects,
            search_worker,
            list_search_mode: Self::list_search_mode_from_options(search_options),
            semantic_search: Self::semantic_search_state(true),
            environment,
        });
        app.settle_selection();
        app.send_search_data();
        app
    }

    /// Create a new app in loading state, reading `environment`
    pub fn new_loading_with_options(
        tool_display: ToolDisplayMode,
        show_thinking: bool,
        keys: KeyBindings,
        scope: ListScope,
        search_options: TuiSearchOptions,
        environment: Environment,
    ) -> Self {
        let conversations = Vec::new();
        let search_worker = spawn_search_worker(environment.clock().clone());

        Self::from_parts(AppParts {
            conversations_snapshot: Self::conversation_snapshot(&conversations),
            conversations,
            searchable: Vec::new(),
            filtered: Vec::new(),
            loading_state: LoadingState::Loading {
                loaded: 0,
                progress: None,
            },
            app_mode: AppMode::List,
            tool_display,
            show_thinking,
            single_file_mode: false,
            keys,
            workspace_filter: scope.workspace_filter,
            workspace: scope.workspace,
            excluded_projects: scope.exclude_projects.into_iter().collect(),
            search_worker,
            list_search_mode: Self::list_search_mode_from_options(search_options),
            semantic_search: Self::semantic_search_state(true),
            environment,
        })
    }

    /// Create an app for viewing `file`, reading `environment`. It doesn't
    /// parse the file: the viewer shows `Loading…` until the background worker
    /// reads it (see [`Self::begin_direct_file_read`]).
    pub fn new_single_file(
        file: DirectFile,
        tool_display: ToolDisplayMode,
        show_thinking: bool,
        keys: KeyBindings,
        environment: Environment,
    ) -> Self {
        let search_worker = spawn_search_worker(environment.clock().clone());
        let mut view = ViewState::initial(file.canonical, None, None, tool_display, show_thinking);
        view.is_copy_missing = true;
        let conversations = Vec::new();
        let mut app = Self::from_parts(AppParts {
            conversations_snapshot: Self::conversation_snapshot(&conversations),
            conversations,
            searchable: Vec::new(),
            filtered: Vec::new(),
            loading_state: LoadingState::Ready,
            app_mode: AppMode::View(view),
            tool_display,
            show_thinking,
            single_file_mode: true,
            keys,
            workspace_filter: false,
            workspace: None,
            excluded_projects: ExcludedProjects::default(),
            search_worker,
            list_search_mode: ListSearchMode::Lexical,
            semantic_search: Self::semantic_search_state(false),
            environment,
        });
        app.direct_file_read = Some(DirectFileJob::Requested);
        app.opened_file_typed_path = Some(file.typed);
        app
    }

    /// [`Self::new_single_file`] for the file at `path`, typed as the cache
    /// finds it, with its read of the file served (see
    /// [`Self::serve_direct_file_read`]) and shown in a viewport 20 rows
    /// high.
    #[cfg(test)]
    pub(crate) fn new_single_file_read(
        path: PathBuf,
        tool_display: ToolDisplayMode,
        show_thinking: bool,
        keys: KeyBindings,
        environment: Environment,
    ) -> Self {
        const VIEWPORT: usize = 20;
        let file = DirectFile {
            typed: path.clone(),
            canonical: path,
        };
        let mut app = Self::new_single_file(file, tool_display, show_thinking, keys, environment);
        app.serve_direct_file_read();
        test_waits::finish_pending_view_reload(&mut app, VIEWPORT);
        app
    }

    /// Run the read of the file opened directly this app asks the
    /// background worker for, as the worker runs it, on a thread of its own,
    /// and hand the app its read. Panics when no read is asked for, or when
    /// the read fails.
    #[cfg(test)]
    pub(crate) fn serve_direct_file_read(&mut self) {
        use crate::tui::supervisor::{JobRequest, test_support::run_job_and_wait};
        let path = self
            .begin_direct_file_read()
            .expect("a read of the file opened directly waits for the worker");
        let request = JobRequest::DirectFile {
            path,
            show_last: self.show_last,
        };
        let read = run_job_and_wait(&self.environment, request).into_direct_file_read();
        self.finish_direct_file_read(read)
            .expect("the file opened directly reads");
    }

    pub fn clock(&self) -> &dyn Clock {
        self.environment.clock().as_ref()
    }

    pub fn today(&self) -> NaiveDate {
        self.clock().today()
    }

    pub fn keys(&self) -> &KeyBindings {
        &self.keys
    }

    /// Append a batch of conversations during loading
    /// Note: Does NOT precompute search text - that's deferred to finish_loading
    pub fn append_conversations(&mut self, new_convs: Vec<Conversation>) {
        let start_idx = self.conversations.len();
        self.conversations.extend(new_convs);
        let end_idx = self.conversations.len();

        let new_filtered = self.filter_indices(start_idx..end_idx);
        self.filtered.extend(new_filtered);
        self.settle_selection();

        if let LoadingState::Loading { loaded, .. } = &mut self.loading_state {
            *loaded = self.conversations.len();
        }
    }

    /// Record how far the loader has got through the source it is on.
    pub fn report_load_progress(&mut self, progress: LoadProgress) {
        if let LoadingState::Loading {
            progress: current, ..
        } = &mut self.loading_state
        {
            *current = Some(progress);
        }
    }

    /// Mark loading as complete: sort, precompute search, and transition to Ready
    pub fn finish_loading(&mut self) {
        let shown: HashSet<PathBuf> = self
            .filtered
            .iter()
            .map(|&index| self.conversations[index].path.clone())
            .collect();
        // Sort all conversations by timestamp (newest first)
        self.conversations
            .sort_by_key(|conversation| std::cmp::Reverse(conversation.timestamp));

        // Reindex after sorting
        for (idx, conv) in self.conversations.iter_mut().enumerate() {
            conv.index = idx;
        }
        // The rows on screen until a query's search results arrive.
        self.filtered = (0..self.conversations.len())
            .filter(|&index| shown.contains(&self.conversations[index].path))
            .collect();
        self.place_selection(self.anchored_target());

        self.rebuild_conversations_snapshot();

        // Now precompute search text (only once, at the end)
        self.searchable = self.search_data_under_list_window();
        self.send_search_data();

        self.loading_state = LoadingState::Ready;
        self.clear_status_set_until_loaded();

        self.invalidate_search_generation();
        self.rerun_query();
    }

    /// Filter the list again with the current query, exclusions and
    /// workspace filter, searching again in semantic mode.
    fn rerun_query(&mut self) {
        self.update_filter();
        if self.list_search_mode == ListSearchMode::Semantic && !self.query.trim().is_empty() {
            self.dispatch_search();
        } else {
            self.prewarm_semantic_cache();
        }
    }

    /// Stops the running request of the list's search and its lines, the
    /// selected result's count, the viewer's search and render, and the
    /// semantic search, each at its next check. Call it when the TUI exits:
    /// the requests then stop before the exit report and the wait for the
    /// cache's free-space checks. The threads run until the app drops.
    pub(crate) fn stop_background_work(&mut self) {
        self.search_generation.stop_awaiting();
        self.stop_selected_count();
        if let Some(worker) = &self.viewer_search {
            worker.stop();
        }
        if let Some(worker) = &self.viewer_render {
            worker.stop();
        }
        self.semantic_search.cancel_sent_requests();
    }

    /// Consume the app and return its conversations
    pub fn into_conversations(self) -> Vec<Conversation> {
        self.conversations
    }

    pub fn loading_state(&self) -> &LoadingState {
        &self.loading_state
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.loading_state, LoadingState::Loading { .. })
    }

    // Getters for UI access
    pub fn filtered(&self) -> &[usize] {
        &self.filtered
    }

    pub fn conversations(&self) -> &[Conversation] {
        &self.conversations
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// The query the results on screen answer, for highlighting them; empty
    /// for the unfiltered list.
    pub fn shown_results_query(&self) -> &str {
        self.shown_results_query.as_deref().unwrap_or("")
    }

    pub fn dialog_mode(&self) -> &DialogMode {
        &self.dialog_mode
    }

    #[cfg(test)]
    pub fn set_dialog_mode_for_test(&mut self, dialog_mode: DialogMode) {
        self.dialog_mode = dialog_mode;
    }

    #[cfg(test)]
    pub fn set_clipboard_writer_for_test(&mut self, clipboard_writer: ClipboardWriter) {
        self.clipboard_writer = clipboard_writer;
    }

    pub fn app_mode(&self) -> &AppMode {
        &self.app_mode
    }

    /// Tests read the message the app recorded and when, also once its time
    /// on the bar has passed or while another status covers it.
    #[cfg(test)]
    pub fn status_message(&self) -> Option<&(String, Moment)> {
        self.status_message.as_ref()
    }

    /// True when the list answered the query as a session id, listed or not.
    pub fn is_session_id_query(&self) -> bool {
        self.session_id_query.is_some()
    }

    /// True while the query names a session that is not in the session cache,
    /// until the list applies the refresh that reads its row.
    pub fn is_session_lookup_loading(&self) -> bool {
        matches!(self.session_id_query, Some(SessionIdQuery::Loading { .. }))
    }

    /// The session id the query named, when no agent stores it.
    pub fn unresolved_session_id(&self) -> Option<&str> {
        match &self.session_id_query {
            Some(SessionIdQuery::Unresolved(id)) => Some(id),
            _ => None,
        }
    }

    /// Name the filters the load ran under, so a list that holds less than the
    /// user expects can say why.
    pub fn set_active_filters(&mut self, filters: Vec<FilterTerm>) {
        self.launch_filter_count = filters.len();
        self.active_filters = filters;
    }

    /// Use the preview the load chose (`--first` / `--last`) for sessions
    /// read again or opened by ID.
    pub fn set_show_last(&mut self, show_last: bool) {
        self.show_last = show_last;
    }

    /// Use the time window the load ran under for sessions new to the list,
    /// and search the rows' messages inside it.
    pub fn set_list_window(&mut self, window: TimeFilter) {
        self.list_window = window;
        if !self.is_loading() {
            self.searchable = self.search_data_under_list_window();
            self.send_search_data();
            self.invalidate_search_generation();
        }
    }

    /// The search data of every row, under the list's window.
    fn search_data_under_list_window(&self) -> Vec<search::SearchableConversation> {
        search::precompute_search_text_within(&self.conversations, &self.list_window)
    }

    /// A term the load reports — sessions a provider ignores — listed after
    /// the filters it started under.
    pub fn add_active_filter(&mut self, filter: FilterTerm) {
        self.active_filters.push(filter);
    }

    /// The filters the list launched with, the terms the last load or refresh
    /// reported, then the count of loaded sessions missing earlier turns.
    pub fn active_filters(&self) -> impl Iterator<Item = &FilterTerm> {
        self.active_filters
            .iter()
            .chain(&self.missing_earlier_turns)
    }

    pub fn has_active_filters(&self) -> bool {
        !self.active_filters.is_empty() || !self.missing_earlier_turns.is_empty()
    }

    fn recount_missing_earlier_turns(&mut self) {
        self.missing_earlier_turns =
            crate::history::missing_earlier_turns_terms(&self.conversations);
    }

    /// The status text for a search still running `SPINNER_DELAY` after its
    /// keystroke: a spinner glyph, `searching`, and from the first second on
    /// the whole seconds elapsed. A search that resolves sooner shows
    /// nothing, so a fast keystroke does not flicker. A new keystroke
    /// restarts the seconds, so the drop to none shows the restart.
    fn search_status_text(&self) -> Option<String> {
        spinner_status(
            SEARCHING_LABEL,
            self.clock().elapsed_since(self.search_started_at?),
        )
    }

    /// The status of the viewer's running search, in the list's form
    /// (`spinner_status`), counted from when the search was sent; `None`
    /// while the search is paused or none runs.
    pub fn view_search_status_text(&self) -> Option<String> {
        let AppMode::View(state) = &self.app_mode else {
            return None;
        };
        let Some(PendingViewSearch::Running { started, .. }) = state.pending_search else {
            return None;
        };
        spinner_status(SEARCHING_LABEL, self.clock().elapsed_since(started))
    }

    /// The status the viewer's mode cell shows in place of the modes: the
    /// open session's update (`⠋ updating 3s`, or `refreshing` for a file
    /// opened directly) over the render of its rows (`⠋ rendering 2s`);
    /// `None` while neither has run `SPINNER_DELAY`.
    pub fn view_mode_cell_status_text(&self) -> Option<String> {
        self.open_session_update_status_text()
            .or_else(|| self.view_render_status_text())
    }

    /// The status of the open session's update, in the search's form, while
    /// the viewer shows it as updating over its rows. The spinner shows from
    /// `SPINNER_DELAY` after the session started showing as updating; the
    /// seconds count from then, or from when a reload's rows last showed,
    /// whichever is later.
    fn open_session_update_status_text(&self) -> Option<String> {
        let AppMode::View(state) = &self.app_mode else {
            return None;
        };
        if self.open_session_status() != Some(OpenSessionStatus::Updating) {
            return None;
        }
        let updating_since = state.updating_since?;
        let counted_since = state
            .reload_rows_shown_at
            .map_or(updating_since, |shown| shown.max(updating_since));
        let label = if self.is_refreshing_open_session() {
            REFRESHING_LABEL
        } else {
            UPDATING_LABEL
        };
        spinner_status_counting(
            label,
            self.clock().elapsed_since(updating_since),
            self.clock().elapsed_since(counted_since),
        )
    }

    /// The status of the viewer's render, in the search's form
    /// (`⠋ rendering 2s`), counted from the first request whose
    /// rows haven't shown; `None` while no render runs, or before
    /// `SPINNER_DELAY`.
    fn view_render_status_text(&self) -> Option<String> {
        let AppMode::View(state) = &self.app_mode else {
            return None;
        };
        let since = state.pending_render?.since;
        spinner_status(RENDERING_LABEL, self.clock().elapsed_since(since))
    }

    /// Record when the open session started showing as updating, for the
    /// spinner and the seconds of its update's status, and forget it once it
    /// doesn't. The event loop calls this on every pass before drawing.
    pub(crate) fn note_open_session_update(&mut self) {
        let is_updating = self.is_open_session_updating();
        let now = self.clock().now();
        if let AppMode::View(state) = &mut self.app_mode {
            state.updating_since = match (is_updating, state.updating_since) {
                (true, Some(since)) => Some(since),
                (true, None) => Some(now),
                (false, _) => None,
            };
        }
    }

    /// The search bar's label after the result count: the counts of
    /// sessions searched without their texts or in texts being read again
    /// ([`describe_search_reads`]). With semantic results on screen, the
    /// semantic search's counts of sessions without semantic turns replace
    /// the list's.
    fn search_reads_label(&self) -> String {
        if let Some(semantic) = self.semantic_search.without_turns
            && self.list_search_mode == ListSearchMode::Semantic
        {
            return describe_search_reads(semantic, 0);
        }
        describe_search_reads(
            self.texts_held.sessions_without_texts,
            self.texts_held.sessions_updating,
        )
    }

    #[cfg(test)]
    pub fn set_search_started_at_for_test(&mut self, started_at: Moment) {
        self.search_started_at = Some(started_at);
    }

    /// How long the open session's count highlight lasts, if one is showing.
    pub fn count_highlight_remaining(&self) -> Option<Duration> {
        let AppMode::View(state) = &self.app_mode else {
            return None;
        };
        state
            .count_highlight?
            .until
            .checked_duration_since(self.clock().now())
    }

    /// The time until something timed on screen changes by itself: a status
    /// message expiring, the count highlight ending, the next check for the
    /// completion of the cache refresh rows wait for, or the next check of
    /// the transcripts of sessions whose refresh failed.
    pub fn next_timed_redraw(&self) -> Option<Duration> {
        [
            self.status_message_remaining(),
            self.count_highlight_remaining(),
            self.store
                .awaiting
                .as_ref()
                .map(|awaiting| awaiting.until_next_check(self.clock())),
            self.store.until_failed_refresh_check(self.clock().now()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The time an event loop without work in flight waits for input: until
    /// the next timed redraw, or an hour when nothing on screen is timed.
    /// Call [`Self::check_awaited_refresh`] and
    /// [`Self::check_failed_refreshes`] first: a check that is due and not
    /// run leaves the wait at zero.
    pub fn idle_wait(&self) -> Duration {
        const NOTHING_TIMED: Duration = Duration::from_secs(3600);
        self.next_timed_redraw().unwrap_or(NOTHING_TIMED)
    }

    pub fn cursor_pos(&self) -> usize {
        self.cursor_pos
    }

    pub fn is_single_file_mode(&self) -> bool {
        self.single_file_mode
    }

    pub fn workspace_filter(&self) -> bool {
        self.workspace_filter
    }

    pub fn list_search_mode(&self) -> ListSearchMode {
        self.list_search_mode
    }

    pub fn has_project_context(&self) -> bool {
        self.workspace.is_some()
    }

    pub fn semantic_toggle_available(&self) -> bool {
        self.semantic_search.available
            && !self
                .keys
                .rename
                .matches(KeyCode::Char('t'), KeyModifiers::CONTROL)
    }

    /// Ask to open the selected session on the next frame; false when nothing
    /// is pending.
    pub fn request_open(&mut self) -> bool {
        if !matches!(self.app_mode, AppMode::List) || self.dialog_mode != DialogMode::None {
            return false;
        }
        if !self.accept_or_report_wait(UserAction::Open) {
            return false;
        }
        let Some(&index) = self
            .selected
            .and_then(|selected| self.filtered.get(selected))
        else {
            return false;
        };
        self.anchor_selection_while_loading();
        let row = &self.conversations[index];
        self.pending_open = Some(PendingOpen {
            path: row.path.clone(),
            source: row.source,
            since: self.clock().now(),
            carried: self.carried_query(index),
            stage: OpenStage::Requested,
        });
        true
    }

    /// The query an open of the row at `index` carries into the viewer: the
    /// query the results on screen answer, with the passage of the row's
    /// semantic result, else its runs of messages inside the list's window.
    /// A session-ID lookup or an empty query carries none.
    fn carried_query(&self, index: usize) -> Option<view_state::CarriedQuery> {
        use view_state::{CarriedPassage, PassageWithoutStop};
        let query = self.shown_results_query().trim();
        let semantic_passage = || {
            Some(CarriedPassage {
                runs: Arc::from([self.semantic_passage(index)?]),
                without_stop: PassageWithoutStop::FirstBlock,
            })
        };
        let window_passage = || {
            Some(CarriedPassage {
                runs: self.window_passage(index)?,
                without_stop: match self.list_search_mode {
                    ListSearchMode::Lexical => PassageWithoutStop::MostTermsLine,
                    ListSearchMode::Semantic => PassageWithoutStop::FirstBlock,
                },
            })
        };
        (self.session_id_query.is_none() && !query.is_empty()).then(|| view_state::CarriedQuery {
            query: query.to_owned(),
            passage: semantic_passage().or_else(window_passage),
        })
    }

    /// The runs of the row at `index`'s messages inside the list's window,
    /// which its search searched; `None` without a window or without a
    /// message inside it.
    fn window_passage(&self, index: usize) -> Option<Arc<[crate::agent::refs::MessageRange]>> {
        self.searchable[index]
            .messages_inside_window()
            .filter(|runs| !runs.is_empty())
            .cloned()
    }

    /// The passage of the semantic result of the row at `index`, from its
    /// first to its last message inside the list's window, as `agent search`
    /// narrows a semantic hit; `None` for a row without a semantic result,
    /// or in lexical mode.
    fn semantic_passage(&self, index: usize) -> Option<crate::agent::refs::MessageRange> {
        if self.list_search_mode != ListSearchMode::Semantic {
            return None;
        }
        let passage = self.semantic_result_metadata(index)?.passage()?;
        self.conversations[index]
            .message_times
            .narrowed_to(passage, &self.list_window)
    }

    /// The action that selects the selected session and exits.
    fn request_select(&mut self) -> Option<Action> {
        if !self.accept_or_report_wait(UserAction::Select) {
            return None;
        }
        self.get_selected_path().map(Action::Select)
    }

    /// True between the open request and the viewer showing the session.
    pub fn is_opening(&self) -> bool {
        self.pending_open.is_some()
    }

    /// The list's bottom bar while a session opens: `Opening…`. From
    /// `SPINNER_DELAY` (100 ms) after the open was requested, a spinner glyph
    /// precedes the label; from one second on, the whole seconds follow it
    /// (`⠋ Opening… 3s`). `None` while no session opens.
    fn opening_status_text(&self) -> Option<String> {
        let since = self.pending_open.as_ref()?.since;
        Some(
            spinner_status(OPENING_LABEL, self.clock().elapsed_since(since))
                .unwrap_or_else(|| OPENING_LABEL.to_owned()),
        )
    }

    /// The list's bottom bar while deletes are queued or running: `Deleting…`
    /// for one session, `Deleting 3 sessions…` for several, with the spinner
    /// and seconds of [`Self::opening_status_text`], counted from when a
    /// delete was last confirmed with none in progress. `None` while none is.
    fn deleting_status_text(&self) -> Option<String> {
        let (count, since) = self.deleting.in_progress()?;
        let label = format!("{}…", deleting_activity(count));
        Some(spinner_status(&label, self.clock().elapsed_since(since)).unwrap_or(label))
    }

    /// The bottom bar while leaving waits for confirmed changes:
    /// `Deleting 3 sessions before leaving… · Esc leaves now`, with the
    /// count, spinner and seconds of [`Self::deleting_status_text`], then
    /// `Renaming before leaving…` once only renames are left, its seconds
    /// counted from the user's quit. `None` until an exit is held.
    pub fn held_exit_status_text(&self) -> Option<String> {
        let held_since = self.exit_held_since?;
        let (activity, since) = match self.deleting.in_progress() {
            Some((count, since)) => (deleting_activity(count), since),
            None => (RENAMING_ACTIVITY.to_owned(), held_since),
        };
        let label = format!("{activity} before leaving…");
        let status = spinner_status(&label, self.clock().elapsed_since(since)).unwrap_or(label);
        Some(format!("{status} · {LEAVE_NOW_HINT}"))
    }

    /// Take the pending open one step, waiting up to `wait` for its read or
    /// its rows: the read starts on `viewer-read`, its rows are rendered on
    /// `viewer-render` for a frame `frame_width` columns wide, and the
    /// viewer shows them. `viewport_height` is the height of the current
    /// frame's viewport; the viewer's first rows show from the top at any
    /// height. True while the open is pending and on the call that ends it, with the
    /// viewer or on the list, so the caller draws the next frame before it
    /// reads any terminal event.
    pub fn complete_pending_open(
        &mut self,
        frame_width: usize,
        viewport_height: usize,
        wait: Duration,
    ) -> bool {
        let Some(pending) = self.pending_open.take() else {
            return false;
        };
        let stage = match pending.stage {
            OpenStage::Requested => {
                let Some(index) = self
                    .conversations
                    .iter()
                    .position(|row| row.path == pending.path && row.source == pending.source)
                else {
                    self.set_status("Session not found".to_owned());
                    return true;
                };
                let row =
                    view_state::OpenedRow::of(&self.conversations[index], pending.carried.clone());
                OpenStage::Reading(view_state::ViewerRead::of_row(
                    row,
                    self.interactive_cache(),
                    self.opening_render_options(frame_width),
                ))
            }
            OpenStage::Reading(read) => match read.finish(wait) {
                Ok(read) => {
                    OpenStage::Rendering(Box::new(self.request_opened_view_rows(read, frame_width)))
                }
                Err(read) => OpenStage::Reading(read),
            },
            OpenStage::Rendering(state) => {
                self.pending_open = Some(PendingOpen {
                    stage: OpenStage::Rendering(state),
                    ..pending
                });
                self.receive_view_render(viewport_height, wait);
                return true;
            }
        };
        self.pending_open = Some(PendingOpen { stage, ..pending });
        true
    }

    /// The viewer's state of the pending open while `viewer-render` renders
    /// its rows.
    fn opening_view(&self) -> Option<&ViewState> {
        self.pending_open.as_ref()?.opening_view()
    }

    /// End the pending open with `rendered`, its rows: show its viewer with
    /// them, `viewport_height` rows high, then follow the finished refreshes
    /// the list has not applied yet.
    fn finish_open(&mut self, viewport_height: usize, rendered: viewer_render::Rendered) {
        if let Some(state) = self.take_opening_view() {
            self.app_mode = AppMode::View(*state);
        }
        self.show_awaited_render(viewport_height, rendered);
        self.follow_unapplied_refreshes();
    }

    /// The pending open's viewer state while its rows render, ending the
    /// open; `None`, the open kept, at an earlier stage.
    fn take_opening_view(&mut self) -> Option<Box<ViewState>> {
        match self.pending_open.take() {
            Some(PendingOpen {
                stage: OpenStage::Rendering(state),
                ..
            }) => Some(state),
            pending => {
                self.pending_open = pending;
                None
            }
        }
    }

    /// True while the file opened directly, already shown, is read again:
    /// after `Ctrl+R`, or while its session refresh runs.
    pub fn is_refreshing_open_session(&self) -> bool {
        self.single_file_mode
            && self.is_open_session_updating()
            && matches!(&self.app_mode, AppMode::View(state) if !state.is_copy_missing)
    }

    /// Show the open session again once its refresh finished: render it once
    /// the read of its copy arrives within `wait`, or the file opened
    /// directly as parsed. A newer refresh's row queued behind the read
    /// starts its own read once the rows of this one show. A tail waiting
    /// for a render to free the shown conversation is put in place once the
    /// conversation is free. True when the read arrived or the waiting tail
    /// was put in place, so the caller draws next.
    pub fn complete_pending_view_refresh(&mut self, wait: Duration) -> bool {
        let Some(reload) = self.pending_view_reload.take() else {
            return false;
        };
        match reload.finish(wait) {
            Ok(ready) => {
                self.pending_view_reload = ready.queued.map(view_state::PendingReload::Queued);
                let draws_next = match ready.arrived {
                    view_state::ArrivedReload::Read(read) => {
                        let (reloaded, read) = *read;
                        self.reload_open_session(reloaded, read);
                        true
                    }
                    view_state::ArrivedReload::WaitingTail(tail) => {
                        self.show_reloaded_conversation(tail)
                    }
                };
                self.start_or_show_queued_reload();
                draws_next
            }
            Err(reload) => {
                self.pending_view_reload = Some(reload);
                false
            }
        }
    }

    /// True while the read of the open session's reload runs.
    pub fn is_reading_open_session(&self) -> bool {
        self.pending_view_reload
            .as_ref()
            .is_some_and(view_state::PendingReload::is_reading)
    }

    /// True while a tail of the open session's reload waits for a render to
    /// free the shown conversation.
    pub fn is_tail_waiting_for_conversation(&self) -> bool {
        self.pending_view_reload
            .as_ref()
            .is_some_and(view_state::PendingReload::is_waiting_to_extend)
    }

    /// Select the row a left-click landed on and ask to open it, as open
    /// (`Enter`) does on the selected row. True when an open is pending.
    pub fn open_clicked_row(&mut self, row: u16, frame_area: Rect) -> bool {
        self.handle_list_click(row, frame_area) && self.request_open()
    }

    /// Handle a left-click in list mode: select the conversation under the cursor.
    /// Returns true if the click landed on a selectable list item; a click on
    /// a deleting row does nothing.
    pub fn handle_list_click(&mut self, row: u16, frame_area: Rect) -> bool {
        if !matches!(self.app_mode, AppMode::List) || self.dialog_mode != DialogMode::None {
            return false;
        }

        // Mirror the layout in render_list_mode: outer 1px border, then split
        // [search bar (2), list (Min 1), bottom bar (1)] — or omit the bottom
        // bar when the inner area is < 4 lines tall.
        let inner_height = frame_area.height.saturating_sub(2);
        let list_y = frame_area.y.saturating_add(1).saturating_add(2);
        let list_height = if inner_height < 4 {
            inner_height.saturating_sub(2)
        } else {
            inner_height.saturating_sub(3)
        };

        if list_height == 0 || row < list_y || row >= list_y.saturating_add(list_height) {
            return false;
        }

        let lines_per_item = list_lines_per_item(self.list_search_mode, self.shown_results_query());
        let items_per_page = (list_height as usize) / lines_per_item;
        if items_per_page == 0 {
            return false;
        }

        let offset = match self.selected {
            Some(sel) => (sel / items_per_page) * items_per_page,
            None => 0,
        };
        let relative_row = (row - list_y) as usize;
        let relative_idx = relative_row / lines_per_item;
        let new_idx = offset + relative_idx;
        if relative_idx < items_per_page && self.is_selectable(new_idx) {
            self.clear_selection_anchor_on_loaded_list();
            self.click_row(new_idx);
            true
        } else {
            false
        }
    }
}

/// ` · 37 sessions loading` while their first read runs, or else
/// ` · 2 sessions updating` while `updating` sessions are read again, then
/// ` · 1 session unreadable` while a read has failed; empty when no count is
/// above zero.
fn describe_search_reads(counts: SessionsWithoutTexts, updating: usize) -> String {
    let (reading, state) = if counts.loading > 0 {
        (counts.loading, "loading")
    } else {
        (updating, "updating")
    };
    [(reading, state), (counts.unreadable, "unreadable")]
        .into_iter()
        .filter(|&(count, _)| count > 0)
        .map(|(count, state)| match count {
            1 => format!(" · 1 session {state}"),
            count => format!(" · {count} sessions {state}"),
        })
        .collect()
}

#[cfg(test)]
mod semantic_test_helpers;

#[cfg(test)]
pub(crate) mod test_waits;

#[cfg(test)]
pub(crate) mod claude_home;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod interaction_tests;

#[cfg(test)]
mod refresh_tests;

#[cfg(test)]
mod search_texts_tests;

#[cfg(test)]
mod drawing_thread_tests;

#[cfg(test)]
mod commit_failure_tests;

#[cfg(test)]
mod listing_tests;

#[cfg(test)]
mod viewer_refresh_tests;

#[cfg(test)]
mod viewer_render_tests;

#[cfg(test)]
mod viewer_search_tests;

#[cfg(test)]
mod open_at_stop_tests;

#[cfg(test)]
mod viewer_tail_tests;

#[cfg(test)]
mod shown_name_tests;

#[cfg(test)]
mod text_block_tests;

#[cfg(test)]
mod call_part_tests;

#[cfg(test)]
pub(crate) mod delete_tests;
