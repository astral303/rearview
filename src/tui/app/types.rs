use crate::history::provider::walk::Canonicaliser;
use crate::history::sqlite_cache::EntryHashes;
use crate::history::{AgentFilter, ExcludedProjects, LoadProgress, OtherRearview, Workspace};
use crate::search::query::ParsedQuery;
use crate::semantic::types::{SemanticExplanation, SemanticScoreBreakdown};
use crate::tui::actions_menu::{MenuAvailability, SessionAction};
use crate::tui::viewer::{
    CallPart, CallRange, DetailCall, EntryRelocation, MessageRange, ParsedConversation,
    RenderOptions, RenderedLine, StopTexts, ToolDisplayMode, ToolOutputId,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Result of running the TUI
#[derive(Clone)]
pub enum Action {
    Select(PathBuf),
    Delete(PathBuf),
    Resume(PathBuf),
    ForkResume(PathBuf),
    /// Refresh the list from the sessions on disk; the TUI handles it and
    /// keeps running.
    Refresh,
    Quit,
}

/// Dialog overlay mode (for confirmations, menus)
#[derive(Clone, Debug, PartialEq)]
pub enum DialogMode {
    /// No dialog shown
    None,
    /// Confirming deletion of the session at `session`, the one the prompt
    /// was opened for
    ConfirmDelete { session: PathBuf },
    /// Export menu (save to file)
    ExportMenu { selected: usize },
    /// Yank menu (copy to clipboard)
    YankMenu { selected: usize },
    /// Help overlay showing keyboard shortcuts
    Help { scroll: usize },
    /// Semantic result debug details
    SemanticDebug,
    /// The filters the load ran under
    ActiveFilters,
    /// Rename the session at `session`, the one the name box was opened for
    Rename {
        session: PathBuf,
        input: String,
        cursor: usize,
    },
    /// The `Ctrl+X` actions menu on the session at `session`, the one it was
    /// opened for; `selected` is the row `▶` marks, `None` when no action is
    /// available
    ActionsMenu {
        session: PathBuf,
        selected: Option<SessionAction>,
        availability: MenuAvailability,
    },
}

impl DialogMode {
    /// The session the actions menu, the delete prompt or the name box was
    /// opened for; `None` for every other dialog.
    pub fn session(&self) -> Option<&Path> {
        match self {
            Self::ConfirmDelete { session }
            | Self::Rename { session, .. }
            | Self::ActionsMenu { session, .. } => Some(session),
            Self::None
            | Self::ExportMenu { .. }
            | Self::YankMenu { .. }
            | Self::Help { .. }
            | Self::SemanticDebug
            | Self::ActiveFilters => None,
        }
    }
}

/// Main application mode
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum AppMode {
    /// List mode - browsing conversations
    List,
    /// View mode - reading a conversation
    View(ViewState),
}

/// The open session's pending refresh, as the viewer labels it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenSessionStatus {
    /// The session is not in the session cache yet.
    Loading,
    /// The viewer shows an out-of-date copy.
    Updating,
    /// The refresh waits for another rearview's activity.
    AnotherRearview(OtherRearview),
}

/// The stop message navigation points at. Replacing the message drops the
/// focused call or text block, because both are inside the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Focus {
    /// Index into `ViewState::message_ranges`.
    pub message_index: usize,
    /// Index into the whole of `ViewState::call_ranges`, not a position among
    /// the message's own calls. `None` while the message itself is focused,
    /// which is always so outside an expanded tool run.
    pub call_index: Option<usize>,
    /// The focused part of the call at `call_index`; `None` while the whole
    /// call, or no call, is focused.
    pub call_part: Option<CallPart>,
    /// The block of the message's text, `None` while the message or a call
    /// is focused. Set alone, without a call, because a tool run has calls
    /// and no text.
    pub text_block: Option<TextBlockFocus>,
}

impl Focus {
    /// The whole message at `message_index`.
    pub fn message(message_index: usize) -> Self {
        Self {
            message_index,
            call_index: None,
            call_part: None,
            text_block: None,
        }
    }

    /// The same stop with the whole call focused instead of a part of it.
    pub fn whole_call(self) -> Self {
        Self {
            call_part: None,
            ..self
        }
    }
}

/// A focused block of a message's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextBlockFocus {
    /// The block's position among the message's text blocks, in row order.
    pub block: usize,
    /// The focused item of a list block, by its index among the list's
    /// items; `None` while the whole block is focused.
    pub item: Option<usize>,
}

/// State for the conversation viewer
#[derive(Clone, Debug)]
pub struct ViewState {
    /// Path to the conversation file (stable identity)
    pub conversation_path: PathBuf,
    /// The agent that recorded the conversation. A session refresh of a file
    /// opened directly that the list doesn't show reads the file as this
    /// agent's. `None` for a file opened directly until the background worker
    /// reads it.
    pub conversation_source: Option<crate::history::Source>,
    /// The conversation's address in the session cache. Re-reads and exports
    /// read its newest copy through it. `None` for a file opened directly
    /// until the background worker lists it, or one outside every root.
    pub cache_address: Option<crate::history::sqlite_cache::SessionAddress>,
    /// The session ID as this conversation's provider recorded it. `None` when
    /// the transcript did not parse; a file name is not guaranteed to be the
    /// session ID.
    pub session_id: Option<String>,
    /// The open session's row's publication of its copy. It decides whether
    /// the view and its exports read a copy as current.
    pub publication: crate::history::sqlite_cache::Publication,
    /// The header's fields, and the source of its height: the catalogue row
    /// of the copy the view shows, or the open session's row while the view
    /// doesn't show a copy. `None` shows the file name alone.
    pub header: Option<HeaderRow>,
    /// The open view's conversation as parsed; empty until a file opened
    /// directly is read.
    pub parsed_conversation: Arc<ParsedConversation>,
    /// The identity of the copy `parsed_conversation` was read from, when
    /// the read found it current. `None` when that read found the copy out
    /// of date, when an open found it missing, and for a file opened
    /// directly that hasn't been read from the cache. A reload whose read
    /// finds the copy missing keeps it, as it keeps the conversation. The
    /// refresh of an unchanged shown copy shows without a read or a render.
    pub shown_copy: Option<CopyIdentity>,
    /// One hash per entry of `parsed_conversation`, read with it: a reload's
    /// read on `viewer-read` shares them, compares them with its copy's and
    /// reads the entries from the first changed entry on. `None` for a file
    /// outside every provider's session roots, before the first read of a
    /// file opened directly, and while an open found the copy missing: the
    /// reload then reads the whole copy.
    pub entry_hashes: Option<Arc<EntryHashes>>,
    /// Current scroll position (line offset)
    pub scroll_offset: usize,
    /// Pre-rendered conversation lines
    pub rendered_lines: Arc<Vec<RenderedLine>>,
    /// The options the shown rows were rendered with, the expanded set
    /// including the outputs whose messages rendered again in place since.
    /// `None` until the first rows show, and while the shown rows mix two
    /// expanded sets: after a message failed to render again in place, until
    /// the whole render requested then shows.
    pub rows_options: Option<RenderOptions>,
    /// Total content height in lines
    pub total_lines: usize,
    /// Tool display mode (hidden/truncated/full)
    pub tool_display: ToolDisplayMode,
    /// Whether to show thinking blocks
    pub show_thinking: bool,
    /// Whether to show timing information (timestamps + durations)
    pub show_timing: bool,
    /// The frame width the rows were rendered for; a frame of another width
    /// renders them again
    pub frame_width: usize,
    /// Search mode state
    pub search_mode: ViewSearchMode,
    /// The search's query, in the session list's query language
    pub search_query: String,
    /// The stops of `search_query`, once its search returned
    pub search_stops: ViewStops,
    /// The rows of the current stop's line, once the rows show it
    pub current_stop_rows: Option<std::ops::Range<usize>>,
    /// The search of `search_query` whose stops haven't arrived yet
    pub pending_search: Option<PendingViewSearch>,
    /// The search texts of `parsed_conversation`, once a search built them
    pub stop_texts: Option<Arc<StopTexts>>,
    /// The first entry whose texts in `stop_texts` a reload replaced; the
    /// next search builds them again
    pub stop_texts_changed_from: Option<usize>,
    /// The current stop's block waits to be shown: each render that shows
    /// part of it takes the next step
    pub reveal: Option<StopReveal>,
    /// The block the open at a passage without a stop scrolls to the top;
    /// taken once the first rows show.
    pub passage_start: Option<PassageStart>,
    /// Message boundary ranges from rendering
    pub message_ranges: Vec<MessageRange>,
    /// The calls inside expanded tool runs, in line order
    pub call_ranges: Vec<CallRange>,
    /// The top-level calls the detail modes drew, for the connectors an
    /// entry rendered again paints
    pub detail_calls: Vec<DetailCall>,
    /// The calls of `call_ranges` and `detail_calls` by block, built again
    /// whenever the shown rows change
    pub call_index: super::view_state::CallIndex,
    /// Where message navigation points, `None` until a message is rendered
    pub focus: Option<Focus>,
    /// Whether message navigation mode is active (shows gutter indicator)
    pub message_nav_active: bool,
    /// Tool outputs expanded independently from global tool display mode
    pub expanded_tool_outputs: BTreeSet<ToolOutputId>,
    /// Blocks a search stop revealed while thinking is hidden, shown until
    /// collapsed or until the viewer closes
    /// ([`crate::tui::viewer::RenderOptions::revealed_blocks`])
    pub revealed_blocks: BTreeSet<crate::tui::viewer::StopPlace>,
    /// Tool output currently under the mouse cursor
    pub hovered_tool_output: Option<ToolOutputId>,
    /// How the view marks a refresh that changed the message count. Each such
    /// refresh replaces it.
    pub count_highlight: Option<CountHighlight>,
    /// True while the session is missing from the session cache, so the
    /// view doesn't show any messages.
    pub is_copy_missing: bool,
    /// The read of the conversation the rows were rendered from.
    pub rows_read: RowsRead,
    /// The render on the `viewer-render` thread whose rows haven't arrived
    /// yet; the shown rows stay until they do.
    pub pending_render: Option<PendingRender>,
    /// Entries, in `parsed_conversation`, whose outputs were expanded or
    /// collapsed after the newest render was requested. Each renders again
    /// in place once the shown rows are that render's and no search shares
    /// them.
    pub entries_to_render_again: BTreeSet<usize>,
    /// Outputs, in `parsed_conversation`, of tool runs in summary mode,
    /// expanded or collapsed after the newest render was requested: a run,
    /// or a call or result inside an expanded run. The run whose rows show
    /// each one renders again in place, as an entry does.
    pub run_outputs_to_render_again: BTreeSet<ToolOutputId>,
    /// An entry: once the shown rows have every expanded output, the first
    /// call of its message is focused if that message is. Expanding a tool
    /// run at its message stop focuses its first call, which only the new
    /// rows show.
    pub focus_first_call_of: Option<usize>,
    /// True from a render's rows showing, or the refresh of an unchanged
    /// shown copy, until nothing waits to show. Then the
    /// deferred copy runs, after the first call of `focus_first_call_of`
    /// is focused, so a copy asked for at a tool run's message stop after
    /// expanding the run copies that call.
    pub runs_deferred_copy_once_shown: bool,
    /// When the open session started showing as updating, for the spinner
    /// of the `updating` and `refreshing` status; `None` while it doesn't.
    pub updating_since: Option<crate::clock::Moment>,
    /// When a reload's rows last showed, or an unchanged shown copy was
    /// last refreshed: the seconds of the `updating` and
    /// `refreshing` status count from then while the session keeps
    /// updating, so they report the current refresh.
    pub reload_rows_shown_at: Option<crate::clock::Moment>,
}

/// The viewer's newest render request, until its rows arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingRender {
    /// The number marking the newest render: rows of any other aren't shown.
    pub generation: u64,
    /// When the first request whose rows haven't shown was made: a newer
    /// request superseding it keeps this moment.
    pub since: crate::clock::Moment,
}

/// The identity of a cached copy: the generation its write gave it and the
/// fingerprint over its transcript and sub-agent transcripts. A rebuild of
/// the cache numbers generations from 1 again; the fingerprint keeps a
/// reused number from matching a copy of other transcripts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyIdentity {
    generation: i64,
    fingerprint: Option<crate::history::fingerprint::CachedFingerprint>,
}

impl CopyIdentity {
    /// The copy `row` is published at; `None` for an unpublished row.
    pub fn of(row: &crate::history::Conversation) -> Option<Self> {
        match row.publication {
            crate::history::sqlite_cache::Publication::Published { generation } => Some(Self {
                generation,
                fingerprint: row.fingerprint,
            }),
            crate::history::sqlite_cache::Publication::Unpublished { .. } => None,
        }
    }
}

/// The read of the open conversation that the viewer's rows show.
#[derive(Clone, Debug)]
pub enum RowsRead {
    /// `ViewState::parsed_conversation`.
    Current,
    /// A read before `ViewState::parsed_conversation`: a reload's read has
    /// arrived, and its rows have not. The relocation finds the rows'
    /// entries in the newer read.
    Earlier(EntryRelocation),
    /// The empty conversation of a file opened directly, before its first
    /// read shows from the top.
    BeforeFirstRead,
}

/// The fields of a session's row that the view's header shows. The row's
/// text stays with the row.
#[derive(Clone, Debug)]
pub struct HeaderRow {
    pub project_name: Option<String>,
    pub custom_title: Option<String>,
    pub summary: Option<String>,
    pub model: Option<String>,
    pub message_count: usize,
    pub duration_minutes: Option<u64>,
    pub total_tokens: u64,
    pub timestamp: chrono::DateTime<chrono::Local>,
}

impl HeaderRow {
    pub fn of(row: &crate::history::Conversation) -> Self {
        Self {
            project_name: row.project_name.clone(),
            custom_title: row.custom_title.clone(),
            summary: row.summary.clone(),
            model: row.model.clone(),
            message_count: row.message_count,
            duration_minutes: row.duration_minutes,
            total_tokens: row.total_tokens,
            timestamp: row.timestamp,
        }
    }

    /// The header of `copy_row`, a copy's catalogue row, showing `title`,
    /// the title stored beside the transcript, in place of its parse's.
    pub fn of_copy(
        mut copy_row: crate::history::Conversation,
        title: Option<&crate::history::provider::SessionTitle>,
    ) -> Self {
        if let Some(title) = title {
            crate::history::provider::apply_external_title(&mut copy_row, title);
        }
        Self::of(&copy_row)
    }

    /// Show `row`'s title and summary in place of this header's: a rename in
    /// rearview sets them on the row before the copy has the new name.
    pub fn take_title_and_summary_of(&mut self, row: &HeaderRow) {
        self.custom_title = row.custom_title.clone();
        self.summary = row.summary.clone();
    }
}

/// A refresh's change in the session's message count, marked until `until`:
/// the total in the bottom bar's line count shows in the session ID color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountHighlight {
    pub until: crate::clock::Moment,
    /// Messages the refresh added below a reader at the bottom. While the view
    /// stays at the bottom, a `↓ N new` badge covers the start of the last
    /// content row.
    pub arrived_below: Option<usize>,
}

/// The viewer's search of its query, until its stops arrive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingViewSearch {
    /// The query changed; the search starts at `due`, after the pause, unless
    /// the query changes again.
    Paused { due: crate::clock::Moment },
    /// The search runs on the viewer's search thread since `started`.
    Running {
        started: crate::clock::Moment,
        arrival: StopsArrival,
    },
}

/// Where the view goes when a search's stops arrive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopsArrival {
    /// The view goes to the first stop ([`ViewStops::first_index`]), unless
    /// it moved from `from` while the search ran.
    AtFirstStop { from: ViewSpot },
    /// The view stays where it is, and the search keeps `kept`, its position
    /// before a reload; without one, the search goes to the first stop.
    KeepsPosition { kept: Option<KeptPosition> },
}

/// The search's position before a reload, by the entries of the reload's
/// copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeptPosition {
    /// On this stop, or else on the first stop in a later entry.
    On(ViewStop),
    /// Before the first stop in an entry after this entry, the entry of the
    /// stop before the position; before every stop when `None`.
    Before { previous_stop_entry: Option<usize> },
}

/// The stops of the viewer's search, in reading order, and the one `n` and
/// `N` are on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewStops {
    pub rule: Option<crate::search::lexical::stops::StopRule>,
    pub stops: Vec<ViewStop>,
    pub position: StopPosition,
    /// The index of the first stop by origin.
    pub first_index: usize,
}

impl ViewStops {
    pub fn current_stop(&self) -> Option<&ViewStop> {
        self.current_index().map(|index| &self.stops[index])
    }

    /// The index of the current stop; none without stops, and before a stop.
    pub fn current_index(&self) -> Option<usize> {
        match self.position {
            StopPosition::On(index) => (index < self.stops.len()).then_some(index),
            StopPosition::Before(_) => None,
        }
    }

    /// The index of the stop next match (`n`) moves to, in reading order,
    /// from the last stop to the first; none without stops.
    pub fn next_index(&self) -> Option<usize> {
        let count = self.stops.len();
        let next = match self.position {
            StopPosition::On(index) => index + 1,
            StopPosition::Before(index) => index,
        };
        (count > 0).then(|| next % count)
    }

    /// The index of the stop previous match (`N`) moves to, from the first
    /// stop to the last; none without stops.
    pub fn previous_index(&self) -> Option<usize> {
        let count = self.stops.len();
        let (StopPosition::On(index) | StopPosition::Before(index)) = self.position;
        (count > 0).then(|| index.checked_sub(1).unwrap_or(count - 1))
    }
}

/// The search's place among its stops, which `n` and `N` move from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopPosition {
    /// On the stop at this index; 0 without stops.
    On(usize),
    /// Before the stop at this index, after the last stop at the stop count:
    /// the open of a semantic result whose passage doesn't contain a stop.
    Before(usize),
}

impl Default for StopPosition {
    fn default() -> Self {
        Self::On(0)
    }
}

/// One stop: a line of a search text, in its block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewStop {
    pub place: crate::tui::viewer::StopPlace,
    pub kind: crate::tui::viewer::StopBlockKind,
    /// The byte range of the stop's line in its text.
    pub line: std::ops::Range<usize>,
    /// The stop's rank among the earlier stops drawn in the same rows: its
    /// block's, or for a prompt, reply or thinking, its entry's.
    pub rank: usize,
}

/// The block an open at a passage without a stop scrolls to the top, and
/// the line of the block it then scrolls onto the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassageStart {
    pub place: crate::tui::viewer::StopPlace,
    pub kind: crate::tui::viewer::StopBlockKind,
    /// `None` for the passage's first shown block.
    pub line: Option<PassageLine>,
}

/// A line of a passage's block that isn't one of the search's stops: the
/// rule of the passage's lines it was found under, and its rank among the
/// lines of that rule drawn before it in the same rows, as
/// [`ViewStop::rank`] counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassageLine {
    pub rule: crate::search::lexical::stops::StopRule,
    pub rank: usize,
}

/// The steps left to show the current stop's block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StopReveal {
    /// The stop's entry splits an expanded tool run once shown: the part
    /// after it expands too.
    pub expands_run_after: bool,
}

/// The view's scroll position and focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewSpot {
    pub scroll_offset: usize,
    pub focus: Option<Focus>,
}

impl ViewSpot {
    pub fn of(state: &ViewState) -> Self {
        Self {
            scroll_offset: state.scroll_offset,
            focus: state.focus,
        }
    }
}

/// Search mode within view
#[derive(Clone, Debug, PartialEq, Default)]
pub enum ViewSearchMode {
    #[default]
    Off,
    /// Typing search query
    Typing,
    /// Search active, navigating results
    Active,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TuiSearchOptions {
    pub default_mode: ListSearchMode,
}

/// The filters that hide sessions from the list, its search results and the
/// semantic search's scope. A session-ID lookup finds a hidden session.
#[derive(Default)]
pub struct ListFilters {
    /// True when the workspace filter is on (`Tab`, `--local`).
    pub workspace_filter: bool,
    /// The workspace the filter narrows to. `None` when the current directory
    /// could not be read. The workspace filter then hides nothing.
    pub workspace: Option<Workspace>,
    /// Projects hidden from the list and its search results
    pub excluded_projects: ExcludedProjects,
    /// The agent whose sessions alone the list shows (`--agent`)
    pub agent: AgentFilter,
}

/// A file the user opened directly (`rearview <file>`).
#[derive(Clone, Debug)]
pub struct DirectFile {
    /// The path as the user typed it, for the viewer's path display (`p`)
    /// and path copy (`Y`).
    pub typed: PathBuf,
    /// The path the cache finds the session's copy by.
    pub canonical: PathBuf,
}

impl DirectFile {
    /// The file at `typed`, canonicalised through `canonicaliser`. Fails when
    /// the path doesn't canonicalise.
    pub fn canonicalise(
        typed: PathBuf,
        canonicaliser: &dyn Canonicaliser,
    ) -> std::io::Result<Self> {
        let canonical = canonicaliser.canonicalise(&typed)?;
        Ok(Self { typed, canonical })
    }
}

impl Default for TuiSearchOptions {
    fn default() -> Self {
        Self {
            default_mode: ListSearchMode::Lexical,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ListSearchMode {
    #[default]
    Lexical,
    Semantic,
}

impl ViewState {
    /// The view before its first render: an empty conversation, timing off,
    /// no frame width yet.
    pub(super) fn initial(
        conversation_path: PathBuf,
        conversation_source: Option<crate::history::Source>,
        session_id: Option<String>,
        tool_display: ToolDisplayMode,
        show_thinking: bool,
    ) -> Self {
        Self {
            conversation_path,
            conversation_source,
            cache_address: None,
            session_id,
            publication: crate::history::sqlite_cache::Publication::Unpublished {
                discovered: Vec::new(),
            },
            header: None,
            parsed_conversation: Arc::new(ParsedConversation::empty()),
            shown_copy: None,
            entry_hashes: None,
            scroll_offset: 0,
            rendered_lines: Arc::default(),
            rows_options: None,
            total_lines: 0,
            tool_display,
            show_thinking,
            show_timing: false,
            frame_width: 0,
            search_mode: ViewSearchMode::Off,
            search_query: String::new(),
            search_stops: ViewStops::default(),
            current_stop_rows: None,
            pending_search: None,
            stop_texts: None,
            stop_texts_changed_from: None,
            reveal: None,
            passage_start: None,
            message_ranges: Vec::new(),
            call_ranges: Vec::new(),
            detail_calls: Vec::new(),
            call_index: Default::default(),
            focus: None,
            message_nav_active: false,
            revealed_blocks: Default::default(),
            expanded_tool_outputs: BTreeSet::new(),
            hovered_tool_output: None,
            count_highlight: None,
            is_copy_missing: false,
            rows_read: RowsRead::Current,
            pending_render: None,
            entries_to_render_again: BTreeSet::new(),
            run_outputs_to_render_again: BTreeSet::new(),
            focus_first_call_of: None,
            runs_deferred_copy_once_shown: false,
            updating_since: None,
            reload_rows_shown_at: None,
        }
    }

    /// True when the last row is on screen, as after the view sticks to the
    /// bottom.
    pub fn is_at_bottom(&self, viewport_height: usize) -> bool {
        self.scroll_offset >= self.total_lines.saturating_sub(viewport_height)
    }

    /// The width every wrap uses: the frame minus the ledger columns, which
    /// hold the timestamp column while timing is shown.
    pub fn content_width(&self) -> usize {
        crate::tui::viewer::content_width(self.frame_width, self.show_timing)
    }

    pub fn focused_message(&self) -> Option<usize> {
        self.focus.map(|focus| focus.message_index)
    }

    pub fn focused_call(&self) -> Option<usize> {
        self.focus.and_then(|focus| focus.call_index)
    }

    pub fn focused_text_block(&self) -> Option<TextBlockFocus> {
        self.focus.and_then(|focus| focus.text_block)
    }

    /// True from the arrival of a reload's read, the first read of a file
    /// opened directly included, until its rows show.
    pub fn awaits_reload_rows(&self) -> bool {
        !matches!(self.rows_read, RowsRead::Current)
    }

    /// `id`, taken from the shown rows, in `parsed_conversation`; `None`
    /// when its entry is gone from a reload's read.
    pub fn id_in_newest_read(&self, id: ToolOutputId) -> Option<ToolOutputId> {
        match &self.rows_read {
            RowsRead::Earlier(relocation) => relocation.tool_output_id(&id),
            RowsRead::Current | RowsRead::BeforeFirstRead => Some(id),
        }
    }

    /// `entry_index`, a shown row's entry, in `parsed_conversation`; `None`
    /// when the entry is gone from a reload's read.
    pub fn entry_in_newest_read(&self, entry_index: usize) -> Option<usize> {
        match &self.rows_read {
            RowsRead::Earlier(relocation) => relocation.get(entry_index),
            RowsRead::Current | RowsRead::BeforeFirstRead => Some(entry_index),
        }
    }
}

impl ListSearchMode {
    pub fn label(self) -> &'static str {
        match self {
            ListSearchMode::Lexical => "lex",
            ListSearchMode::Semantic => "sem",
        }
    }
}

pub const LIST_LINES_PER_ITEM: usize = 3;

pub fn list_lines_per_item(_mode: ListSearchMode, query: &str) -> usize {
    let parsed = ParsedQuery::parse(query);
    if !parsed.literals().is_empty() {
        4
    } else {
        LIST_LINES_PER_ITEM
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SemanticProgress {
    #[default]
    Idle,
    InitializingModel,
    CacheReady,
    Embedding {
        completed: usize,
        total: usize,
    },
    Ranking,
    Complete,
    EmptyCorpus,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SemanticResultMetadata {
    pub kind: SemanticResultKind,
    pub score_breakdown: SemanticScoreBreakdown,
    pub explanation: SemanticExplanation,
}

impl SemanticResultMetadata {
    /// The messages of the passage the result was ranked for; `None` for an
    /// exact match, whose message range is a placeholder.
    pub fn passage(&self) -> Option<crate::agent::refs::MessageRange> {
        match self.kind {
            SemanticResultKind::Embedded => Some(self.explanation.chunk.message_range),
            SemanticResultKind::ExactText => None,
        }
    }
}

/// The search a semantic result comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticResultKind {
    /// The ranking of embedded passages.
    Embedded,
    /// The lexical search of a query of quoted text alone.
    ExactText,
}

/// Loading state for the TUI
#[derive(Clone, Debug)]
pub enum LoadingState {
    /// Still loading: `loaded` rows so far, and how far the loader has got
    /// through the source it is on, once it has said.
    Loading {
        loaded: usize,
        progress: Option<LoadProgress>,
    },
    /// All conversations loaded and ready
    Ready,
}
