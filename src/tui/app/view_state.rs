use super::session_store::{FinishedRefresh, ReadCause, SessionCopy};
use super::text_block_focus::list_of_item;
use super::viewer_render::Rendered;
use super::viewer_search::{CarriedSearch, SearchedTexts, find_stops_among};
use super::{
    App, AppMode, CopyIdentity, CountHighlight, DialogMode, Focus, HeaderRow, KeptPosition,
    OpenSessionStatus, PassageLine, PassageStart, PendingRender, PendingViewSearch, RowsRead,
    StopPosition, StopReveal, StopsArrival, TextBlockFocus, ViewSearchMode, ViewSpot, ViewState,
    ViewStop, ViewStops,
};
use crate::history::provider::{RenamedTitle, SessionRead, SessionTitle, TitleAndSummary};
use crate::history::sqlite_cache::{AdoptedCopy, EntryHashes, Publication, SessionAddress};
use crate::history::{Conversation, InteractiveCache, InteractiveRead, Source};
use crate::log_entry::{LogEntry, RECAP_LABEL};
use crate::search::lexical::stops::{SessionStops, Stop, StopFinder, StopQuery, StopRule};
use crate::search::query::QueryKind;
use crate::tui::ui;
use crate::tui::viewer::{
    BlockLocation, CallArea, CallPart, CallRange, ConversationTail, DetailCall, EntryRelocation,
    MessageInPlace, MessageRange, ParsedConversation, RenderOptions, RenderedConversation,
    RenderedLine, ReplacedEntries, ReplacedRows, RereadConversation, RowsToRender, ShownRender,
    ShownRows, StopBlockKind, StopPlace, StopText, StopTexts, ToolOutputId, ViewedConversation,
    drawn_block_order, entry_rendering_alone, message_showing,
    parse_conversation_file_interactively, render_message_in_place,
    reread_conversation_interactively, row_content_column, splice_tail, stop_line_rows,
    tail_render_start, term_highlights, tool_run_containing,
};
use ratatui::prelude::*;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// The pause after the last edit of the viewer's query before its search is
/// sent. The keys of a paste arrive less than the pause apart and run one
/// search.
pub(crate) const VIEW_SEARCH_PAUSE: Duration = Duration::from_millis(100);

/// The open session's row as its finished refresh read it, for the viewer's
/// read of the session from the cache.
pub(super) struct ReloadedSession {
    publication: Publication,
    /// The copy the row is published at; `None` for an unpublished row and
    /// a file outside every provider's session roots.
    copy: Option<CopyIdentity>,
    session_id: Option<String>,
    /// The header of the row the refresh listed, or of the row a file outside
    /// every provider's session roots parsed into.
    row: Option<HeaderRow>,
    /// The title stored beside the transcript, as the listed row shows it.
    external_title: Option<SessionTitle>,
    /// The row's address in the cache; `None` for a file outside every
    /// provider's session roots.
    address: Option<SessionAddress>,
    /// The conversation a file outside every provider's session roots parsed
    /// into; `None` for a session the viewer reads from the cache.
    parsed: Option<Arc<ParsedConversation>>,
}

impl ReloadedSession {
    /// The file opened directly, outside every provider's session roots, as
    /// the background worker parsed it into `row`.
    pub(super) fn parsed(conversation: ParsedConversation, row: Option<&Conversation>) -> Self {
        Self {
            publication: Publication::Unpublished {
                discovered: Vec::new(),
            },
            copy: None,
            session_id: row.map(|row| row.session_id.clone()),
            row: row.map(HeaderRow::of),
            external_title: None,
            address: None,
            parsed: Some(Arc::new(conversation)),
        }
    }

    /// True when the row is published at the copy the view shows.
    fn is_copy_of(&self, state: &ViewState) -> bool {
        self.copy.is_some() && self.copy == state.shown_copy
    }
}

impl ViewState {
    /// The options the conversation renders with: the view's modes, width
    /// and expanded outputs, `today` and `zone`.
    fn render_options(&self, today: chrono::NaiveDate, zone: crate::clock::Zone) -> RenderOptions {
        RenderOptions {
            tool_display: self.tool_display,
            show_thinking: self.show_thinking,
            show_timing: self.show_timing,
            content_width: self.content_width(),
            revealed_blocks: self.revealed_blocks.clone(),
            expanded_tool_outputs: self.expanded_tool_outputs.clone(),
            can_expand: true,
            today,
            zone,
        }
    }

    /// Open `opening`, the list's query, as the view's search, on its first
    /// stop or at its passage's start. The first render shows the stop's
    /// block or the passage's start; the view goes there once the rows show.
    fn open_carried_search(&mut self, opening: OpeningSearch) {
        self.search_mode = ViewSearchMode::Active;
        self.search_query = opening.search.query;
        self.search_stops = opening.stops;
        self.stop_texts = Some(opening.search.texts);
        self.revealed_blocks.extend(opening.revealed_blocks);
        self.expanded_tool_outputs.extend(opening.expanded_run);
        self.passage_start = opening.passage_start;
        if self.search_stops.current_stop().is_some() {
            self.reveal = Some(StopReveal::default());
        }
    }

    /// Replace the view's publication with `reloaded`'s, or with the
    /// publication of the copy the read adopted in the row's place. The
    /// header shows `copy_row`, the catalogue row of the copy the view
    /// shows, or `reloaded`'s row while the view doesn't show a copy.
    fn show_reloaded_row(&mut self, reloaded: ReloadedHeader, copy_row: Option<Box<Conversation>>) {
        if let Some(row) = reloaded.row {
            self.header = Some(row);
        }
        self.publication = reloaded.publication;
        self.show_copy_header_and_adopt(
            copy_row,
            reloaded.external_title.as_ref(),
            reloaded.adopted,
        );
    }

    /// Replace the view's conversation with `conversation`, read from the
    /// copy `copy` identifies when the read found it current, with
    /// `entry_hashes`, the hashes of its entries the read returned.
    fn replace_conversation(
        &mut self,
        conversation: Arc<ParsedConversation>,
        copy: Option<CopyIdentity>,
        entry_hashes: Option<EntryHashes>,
    ) {
        self.parsed_conversation = conversation;
        self.shown_copy = copy;
        self.entry_hashes = entry_hashes.map(Arc::new);
        self.stop_texts = None;
        self.stop_texts_changed_from = None;
    }

    /// The shown copy's entry hashes for a reload's read to compare with its
    /// copy's; `None` when the view doesn't have them, or has another count
    /// of them than of entries. The reload then reads the whole copy.
    fn hashes_for_tail_read(&self) -> Option<Arc<EntryHashes>> {
        self.entry_hashes
            .clone()
            .filter(|hashes| hashes.len() == self.parsed_conversation.entry_count())
    }

    /// Show `arrived` in place of the shown rows, its messages and calls in
    /// place of theirs. Returns the rows no longer shown, and for a tail the
    /// rows it replaced.
    fn put_arrived_rows(
        &mut self,
        arrived: ArrivedRows,
    ) -> (Arc<Vec<RenderedLine>>, Option<ReplacedRows>) {
        match arrived {
            ArrivedRows::Whole(rendered) => {
                let replaced =
                    std::mem::replace(&mut self.rendered_lines, Arc::new(rendered.lines));
                self.message_ranges = rendered.messages;
                self.call_ranges = rendered.calls;
                self.detail_calls = rendered.detail_calls;
                (replaced, None)
            }
            ArrivedRows::Tail { row, tail } => {
                let lines = Arc::get_mut(&mut self.rendered_lines)
                    .expect("the shown rows are released once replaced");
                let shown = ShownRows {
                    lines,
                    messages: &mut self.message_ranges,
                    calls: &mut self.call_ranges,
                    detail_calls: &mut self.detail_calls,
                };
                let spliced = splice_tail(shown, tail, row);
                (Arc::new(spliced.removed), Some(spliced.replaced))
            }
        }
    }

    /// Index the calls of the shown rows by block, for the rows of a stop.
    fn index_calls(&mut self) {
        self.call_index =
            CallIndex::of(&self.message_ranges, &self.call_ranges, &self.detail_calls);
    }

    /// The rows to render with `options` once a tail is put after the kept
    /// entries of the conversation, in place of `replaced`: the tail
    /// [`tail_render_start`] finds after the shown rows. The whole
    /// conversation renders again while the shown rows are not a render of
    /// the conversation before the tail with the options they record:
    /// before the first rows show, while a render is pending, and while a
    /// message waits to render again in place.
    fn rows_after_tail(&self, replaced: &ReplacedEntries, options: &RenderOptions) -> RowsToRender {
        let are_rows_current = matches!(self.rows_read, RowsRead::Current)
            && self.pending_render.is_none()
            && self.entries_to_render_again.is_empty()
            && self.run_outputs_to_render_again.is_empty();
        match &self.rows_options {
            Some(rows_options) if are_rows_current => tail_render_start(
                ShownRender::before(
                    replaced,
                    &self.parsed_conversation,
                    &self.message_ranges,
                    rows_options,
                ),
                &self.parsed_conversation,
                replaced.first_changed(),
                options,
            ),
            _ => RowsToRender::Whole,
        }
    }

    /// Show `reloaded`, the refresh of an unchanged shown copy, without a
    /// read or a render. The header keeps the copy row's fields,
    /// as a reload of the same copy shows them. The deferred copy runs in
    /// the pass that finds nothing waiting to show, after the first call of
    /// `focus_first_call_of` is focused.
    fn show_row_over_its_copy(&mut self, reloaded: ReloadedSession, now: crate::clock::Moment) {
        if let (Some(header), Some(row)) = (&mut self.header, &reloaded.row) {
            header.take_title_and_summary_of(row);
        }
        self.publication = reloaded.publication;
        self.cache_address = reloaded.address;
        self.session_id = reloaded.session_id;
        self.reload_rows_shown_at = Some(now);
        self.runs_deferred_copy_once_shown = true;
    }

    /// Show `copy_row`, the catalogue row of the copy the view shows, as the
    /// header, and read the open session's copies against `adopted`'s
    /// publication. Without a row, the header stays as it is.
    ///
    /// The header keeps the row's title and summary: a rename in rearview
    /// sets them before the copy has the new name. A copy the read adopted
    /// in the row's place names the session instead, with `external_title`,
    /// the title the row shows from beside the transcript, over its parse's
    /// title.
    fn show_copy_header_and_adopt(
        &mut self,
        copy_row: Option<Box<Conversation>>,
        external_title: Option<&SessionTitle>,
        adopted: Option<AdoptedCopy>,
    ) {
        let is_adopted = adopted.is_some();
        if let Some(adopted) = adopted {
            self.publication = adopted.publication;
        }
        let Some(copy_row) = copy_row else {
            return;
        };
        let mut header = HeaderRow::of_copy(*copy_row, external_title);
        if !is_adopted && let Some(row) = &self.header {
            header.take_title_and_summary_of(row);
        }
        self.header = Some(header);
    }

    /// Show the open session renamed to `title`, as its row shows it.
    /// `renamed` is the place the rename put the title.
    pub(super) fn show_renamed(&mut self, title: &str, renamed: &RenamedTitle) {
        if let Some(header) = &mut self.header {
            let shown = renamed.shown(
                title,
                &TitleAndSummary {
                    custom_title: header.custom_title.take(),
                    summary: header.summary.take(),
                },
            );
            header.custom_title = shown.custom_title;
            header.summary = shown.summary;
        }
    }

    /// Show `title`, the title kept beside the open session's transcript, in
    /// the header, as [`TitleAndSummary::shown`] decides.
    fn show_retitled(&mut self, title: &SessionTitle) {
        if let Some(header) = &mut self.header {
            let shown = TitleAndSummary::shown(&TitleAndSummary::default(), Some(title));
            header.custom_title = shown.custom_title;
            header.summary = shown.summary;
        }
    }
}

/// Rows a render returned to show in place of the viewer's.
enum ArrivedRows {
    /// A render of every entry, in place of every shown row.
    Whole(RenderedConversation),
    /// A render of the tail, in place of the shown rows from `row` on.
    Tail {
        row: usize,
        tail: RenderedConversation,
    },
}

impl ArrivedRows {
    fn into_lines(self) -> Vec<RenderedLine> {
        match self {
            Self::Whole(rendered) | Self::Tail { tail: rendered, .. } => rendered.lines,
        }
    }
}

/// The entries of a [`RereadConversation`] as the view takes them, without
/// the copy's entry hashes and catalogue row.
enum ReloadedEntries {
    /// Every entry, as a conversation that replaces the shown one.
    Whole(Arc<ParsedConversation>),
    /// The entries from the first changed entry on. The view puts them
    /// after the entries it keeps of the shown conversation.
    Tail(ConversationTail),
}

/// [`ReloadedEntries`] with the values the view shows with them: the
/// identity and the entry hashes of the copy read, the header, and the
/// session's id.
pub(super) struct ReloadedConversation {
    entries: ReloadedEntries,
    /// The copy the entries were read from, when the read found it current.
    copy: Option<CopyIdentity>,
    /// One hash per entry of that copy.
    entry_hashes: Option<EntryHashes>,
    /// The refreshed row.
    header: ReloadedHeader,
    /// The catalogue row of the copy read.
    copy_row: Option<Box<Conversation>>,
    session_id: Option<String>,
}

/// The open session's refreshed row once its refresh is read again, with its
/// `publication`, and `adopted`, the copy the read adopted in its place.
struct ReloadedHeader {
    row: Option<HeaderRow>,
    external_title: Option<SessionTitle>,
    publication: Publication,
    adopted: Option<AdoptedCopy>,
}

/// The viewer's read of the open session, its next step recorded, or the
/// file opened directly as parsed.
struct ViewerCopy<C> {
    /// The copy's entries as the read returned them: a conversation for an
    /// open, [`ReloadedEntries`] for a reload. `None` when the copy is
    /// missing.
    entries: Option<C>,
    /// The catalogue row of the copy.
    row: Option<Box<Conversation>>,
    /// The copy the read adopted in the row's place.
    adopted: Option<AdoptedCopy>,
    /// The copy's identity, when the read found it current.
    identity: Option<CopyIdentity>,
    /// One hash per entry of the copy, as [`ViewState::entry_hashes`]
    /// keeps them.
    entry_hashes: Option<EntryHashes>,
}

impl<C> ViewerCopy<C> {
    /// `copy`, a read's copy. `parts` separates it into its entries, one
    /// hash per entry and its catalogue row.
    fn of<V>(
        copy: SessionCopy<V>,
        parts: impl FnOnce(V) -> (C, EntryHashes, Option<Box<Conversation>>),
    ) -> Self {
        let (viewed, adopted, is_current) = match copy {
            SessionCopy::Current(current) => {
                let (viewed, adopted) = current.into_parts();
                (viewed, adopted, true)
            }
            SessionCopy::Older(viewed) => (viewed, None, false),
            SessionCopy::Missing => return Self::missing(),
        };
        let (conversation, entry_hashes, row) = parts(viewed);
        let identity = if is_current {
            row.as_deref().and_then(CopyIdentity::of)
        } else {
            None
        };
        Self {
            entries: Some(conversation),
            row,
            adopted,
            identity,
            entry_hashes: Some(entry_hashes),
        }
    }

    fn missing() -> Self {
        Self {
            entries: None,
            row: None,
            adopted: None,
            identity: None,
            entry_hashes: None,
        }
    }
}

impl ViewerCopy<ReloadedEntries> {
    /// The file opened directly, parsed into `conversation`.
    fn parsed(conversation: Arc<ParsedConversation>) -> Self {
        Self {
            entries: Some(ReloadedEntries::Whole(conversation)),
            ..Self::missing()
        }
    }
}

/// A copy or export asked for while the open session's refresh was pending,
/// or an export asked for while its copy was out of date or missing.
pub(super) enum DeferredCopy {
    /// The export menu's `option`, to the clipboard or to a file.
    Export { option: usize, to_clipboard: bool },
    /// The focused message or call, in a viewport `viewport_height` rows high.
    Focused { viewport_height: usize },
}

/// A row the viewer opens, as the list held it when the open began.
pub(super) struct OpenedRow {
    path: PathBuf,
    source: Source,
    session_id: String,
    publication: Publication,
    cache_address: Option<SessionAddress>,
    external_title: Option<SessionTitle>,
    header: HeaderRow,
    /// `None` opens the viewer at its top without a search.
    carried: Option<CarriedQuery>,
}

/// The list's query an open carries into the viewer as its search.
#[derive(Clone, Debug)]
pub(super) struct CarriedQuery {
    pub(super) query: String,
    /// The result's passage, where the open goes. `None` opens at the
    /// query's first stop.
    pub(super) passage: Option<CarriedPassage>,
}

/// The passage of a result an open goes to: a semantic result's passage, or
/// under the list's window the result's runs of messages inside it.
#[derive(Clone, Debug)]
pub(super) struct CarriedPassage {
    pub(super) runs: Arc<[crate::agent::refs::MessageRange]>,
    pub(super) without_stop: PassageWithoutStop,
}

/// The place an open goes to in a passage without a stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PassageWithoutStop {
    /// The passage's first shown block: a semantic result's passage.
    FirstBlock,
    /// The passage's first line by precedence of those containing the most
    /// terms, the line the list's row shows under its window; the first
    /// shown block without a line containing a term.
    MostTermsLine,
}

impl OpenedRow {
    /// `row`, opened with `carried` as its search.
    pub(super) fn of(row: &Conversation, carried: Option<CarriedQuery>) -> Self {
        Self {
            path: row.path.clone(),
            source: row.source,
            session_id: row.session_id.clone(),
            publication: row.publication.clone(),
            cache_address: row.cache_address.clone(),
            external_title: row.external_title.clone(),
            header: HeaderRow::of(row),
            carried,
        }
    }

    /// The viewer's read of the row's copy in `cache`, with the entries of
    /// the carried passage; `None` for a row without an address in the
    /// cache.
    fn read(&self, cache: &InteractiveCache) -> Option<InteractiveRead<ViewedConversation>> {
        let address = self.cache_address.as_ref()?;
        Some(parse_conversation_file_interactively(
            cache,
            address,
            &self.publication,
            self.carried
                .as_ref()
                .and_then(|carried| Some(&*carried.passage.as_ref()?.runs)),
        ))
    }
}

/// A read of the session cache for the viewer, running on a thread of its
/// own so the drawing thread keeps drawing while it runs.
pub(super) struct ViewerRead<T> {
    read: mpsc::Receiver<T>,
    thread: std::thread::JoinHandle<()>,
}

/// A row the viewer opens, with the viewer's read of its copy and the stops
/// of the query it carries in that copy.
pub(super) type RowRead = (
    OpenedRow,
    Option<InteractiveRead<ViewedConversation>>,
    Option<OpeningSearch>,
);

/// The list's query an open carries, with its stops and the blocks the
/// first render shows for the target entry.
pub(super) struct OpeningSearch {
    search: CarriedSearch,
    stops: ViewStops,
    /// The target entry's blocks that show with thinking alone.
    revealed_blocks: Vec<StopPlace>,
    /// The tool run containing the target entry.
    expanded_run: Option<ToolOutputId>,
    /// The block shown at the top for a passage without a stop.
    passage_start: Option<PassageStart>,
}

/// Where an open with a carried query goes.
enum OpeningTarget {
    /// The stop at this index.
    Stop(usize),
    /// The place a passage without a stop opens at, and the places to reveal
    /// while thinking hides it.
    PassageStart {
        start: PassageStart,
        reveal: Vec<StopPlace>,
    },
}

impl OpeningTarget {
    /// The first stop by precedence among the stops in `passage_entries`.
    /// Without one, the place `without_stop` names: the passage's first line
    /// by precedence of those containing the most terms, revealed; or the
    /// first block of the passage's first entry of the session's own thread
    /// a render with `show_thinking` draws, or else of that first entry,
    /// revealed. A passage without an entry of the session's own thread
    /// opens at a sub-agent's entry the same way.
    fn in_passage(
        conversation: &ParsedConversation,
        search: &CarriedSearch,
        passage_entries: &[usize],
        without_stop: PassageWithoutStop,
        show_thinking: bool,
    ) -> Self {
        let texts = search.texts.texts();
        let is_in_passage = |text: usize| {
            passage_entries
                .binary_search(&texts[text].place.entry_index)
                .is_ok()
        };
        let first_in_passage = search
            .stops
            .first_by_precedence_among(|stop| is_in_passage(stop.text));
        if let Some(index) = first_in_passage {
            return Self::Stop(index);
        }
        if without_stop == PassageWithoutStop::MostTermsLine
            && let Some((line, rule)) = first_most_terms_line(search, is_in_passage)
        {
            let reveal = if show_thinking {
                Vec::new()
            } else {
                blocks_hidden_with_thinking(conversation, &line)
            };
            let start = PassageStart {
                place: line.place,
                kind: line.kind,
                line: Some(PassageLine {
                    rule,
                    rank: line.rank,
                }),
            };
            return Self::PassageStart { start, reveal };
        }
        let own_entries = passage_entries
            .iter()
            .copied()
            .filter(|&entry_index| {
                conversation
                    .entry(entry_index)
                    .is_some_and(|entry| !is_subagent_entry(entry))
            })
            .collect::<Vec<_>>();
        let entries = if own_entries.is_empty() {
            passage_entries
        } else {
            &own_entries
        };
        let (entry, reveal) = match first_entry_drawn(conversation, entries, show_thinking) {
            Some(entry) => (entry, Vec::new()),
            None => (entries[0], vec![StopPlace::first_of(entries[0])]),
        };
        Self::PassageStart {
            start: first_block_shown(&search.texts, entry, show_thinking),
            reveal,
        }
    }

    /// The entry the open goes to, among `stops`.
    fn entry_index(&self, stops: &ViewStops) -> usize {
        match self {
            Self::Stop(index) => stops.stops[*index].place.entry_index,
            Self::PassageStart { start, .. } => start.place.entry_index,
        }
    }
}

impl OpeningSearch {
    /// The stops of `query` in `conversation`, and the blocks that show the
    /// target entry once `conversation` renders with `options`: found on
    /// the thread that read it, before its first render.
    ///
    /// The open goes to the first stop by precedence among the stops in
    /// `passage_entries`, a result's passage; without one, to the place
    /// `without_stop` names, the search before the next stop. Without
    /// passage entries, it goes to the query's first stop.
    fn find(
        conversation: &ParsedConversation,
        query: String,
        passage_entries: &[usize],
        without_stop: PassageWithoutStop,
        mut options: RenderOptions,
    ) -> Self {
        let search = CarriedSearch::find(conversation, query);
        let mut stops = ViewStops::of(&search.texts, &search.stops);
        let target = if passage_entries.is_empty() {
            stops.current_index().map(OpeningTarget::Stop)
        } else {
            let target = OpeningTarget::in_passage(
                conversation,
                &search,
                passage_entries,
                without_stop,
                options.show_thinking,
            );
            stops.position = match &target {
                OpeningTarget::Stop(index) => StopPosition::On(*index),
                OpeningTarget::PassageStart { start, .. } => StopPosition::Before(
                    stops
                        .stops
                        .partition_point(|stop| stop.place.entry_index <= start.place.entry_index),
                ),
            };
            Some(target)
        };
        let revealed_blocks = match &target {
            Some(OpeningTarget::Stop(index)) if !options.show_thinking => {
                blocks_hidden_with_thinking(conversation, &stops.stops[*index])
            }
            Some(OpeningTarget::PassageStart { reveal, .. }) => reveal.clone(),
            _ => Vec::new(),
        };
        options
            .revealed_blocks
            .extend(revealed_blocks.iter().copied());
        let expanded_run = target.as_ref().and_then(|target| {
            tool_run_containing(conversation, &options, target.entry_index(&stops))
        });
        let passage_start = match target {
            Some(OpeningTarget::PassageStart { start, .. }) => Some(start),
            _ => None,
        };
        Self {
            search,
            stops,
            revealed_blocks,
            expanded_run,
            passage_start,
        }
    }
}

/// The first line by precedence of the lines containing the most terms of
/// `search`'s query among its texts `is_in_passage` accepts, given each
/// text's index, with the rule it was found under; `None` when none of them
/// contains a term. The list's row shows this line for a result without a
/// line of every term inside the list's window.
fn first_most_terms_line(
    search: &CarriedSearch,
    is_in_passage: impl Fn(usize) -> bool,
) -> Option<(ViewStop, StopRule)> {
    let lines = find_stops_among(&search.texts, &search.query, is_in_passage);
    let first = lines.first_by_precedence()?;
    Some((
        ViewStop::ranked_among(&search.texts, &lines.stops, first),
        lines.rule,
    ))
}

/// The first of `entries` a render with `show_thinking` draws before any
/// block is revealed; `None` when it draws none of them.
fn first_entry_drawn(
    conversation: &ParsedConversation,
    entries: &[usize],
    show_thinking: bool,
) -> Option<usize> {
    entries.iter().copied().find(|&entry_index| {
        show_thinking
            || conversation.entry(entry_index).is_some_and(|entry| {
                !is_shown_only_with_thinking(entry) && !is_thinking_only_reply(entry)
            })
    })
}

/// The first block of the entry at `entry_index` among `texts`: the first
/// other than thinking unless `show_thinking`. The entry's first place, as
/// text, when `texts` doesn't contain any of its blocks.
fn first_block_shown(texts: &StopTexts, entry_index: usize, show_thinking: bool) -> PassageStart {
    let texts = texts.texts();
    let entry_texts = &texts[texts.partition_point(|text| text.place.entry_index < entry_index)..];
    let mut entry_texts = entry_texts
        .iter()
        .take_while(|text| text.place.entry_index == entry_index);
    let first = entry_texts.clone().next();
    entry_texts
        .find(|text| show_thinking || text.kind != StopBlockKind::Thinking)
        .or(first)
        .map_or(
            PassageStart {
                place: StopPlace::first_of(entry_index),
                kind: StopBlockKind::Text,
                line: None,
            },
            |text| PassageStart {
                place: text.place,
                kind: text.kind,
                line: None,
            },
        )
}

/// True for a reply whose blocks are all thinking.
fn is_thinking_only_reply(entry: &LogEntry) -> bool {
    matches!(entry, LogEntry::Assistant { message, .. }
        if !message.content.is_empty()
            && message
                .content
                .iter()
                .all(|block| matches!(block, crate::log_entry::ContentBlock::Thinking { .. })))
}

/// The open session's row as its finished refresh read it, with the viewer's
/// read of its copy; `None` for a row without an address in the cache.
pub(super) type ReloadRead = (ReloadedSession, Option<ReloadedCopy>);

/// A reload's read of the open session's copy before its next step is
/// recorded: a [`RereadConversation`] with the hashes it was compared with.
pub(super) struct ReloadedCopy {
    reread: InteractiveRead<RereadConversation>,
    /// The shown copy's entry hashes the read compared its copy's with;
    /// `None` for a read of the whole copy without a comparison.
    compared_with: Option<Arc<EntryHashes>>,
}

impl ReloadedCopy {
    /// The copy `cache` keeps at `address` for a row whose publication is
    /// `publication`: its tail after the entries equal to the shown copy's,
    /// by `shown_hashes`, or the whole copy without them.
    fn read(
        cache: &InteractiveCache,
        address: &SessionAddress,
        publication: &Publication,
        shown_hashes: Option<Arc<EntryHashes>>,
    ) -> Self {
        let reread = match &shown_hashes {
            Some(shown) => reread_conversation_interactively(cache, address, publication, shown),
            None => parse_conversation_file_interactively(cache, address, publication, None)
                .map(|viewed| RereadConversation::Whole(Box::new(viewed))),
        };
        Self {
            reread,
            compared_with: shown_hashes,
        }
    }
}

impl ViewerRead<RowRead> {
    /// The viewer's read of `row`'s copy in `cache`, and the stops of the
    /// query it carries in that copy, with the blocks that show where the
    /// open goes once the copy renders with `options`.
    pub(super) fn of_row(
        mut row: OpenedRow,
        cache: InteractiveCache,
        options: RenderOptions,
    ) -> Self {
        Self::start(move || {
            let read = row.read(&cache);
            let carried = row.carried.take().and_then(|carried| {
                let viewed = read.as_ref()?.copy()?;
                let without_stop = carried
                    .passage
                    .map_or(PassageWithoutStop::FirstBlock, |passage| {
                        passage.without_stop
                    });
                Some(OpeningSearch::find(
                    &viewed.conversation,
                    carried.query,
                    &viewed.passage_entries,
                    without_stop,
                    options,
                ))
            });
            (row, read, carried)
        })
    }
}

impl<T: Send + 'static> ViewerRead<T> {
    fn start(read: impl FnOnce() -> T + Send + 'static) -> Self {
        let (send, receive) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("viewer-read".into())
            .spawn(move || {
                let _ = send.send(read());
            })
            .expect("failed to spawn the viewer's read thread");
        Self {
            read: receive,
            thread,
        }
    }

    /// The read, once it lands within `wait`; `Err(self)` while it runs. A
    /// panic on the read's thread resumes here.
    pub(super) fn finish(self, wait: Duration) -> Result<T, Self> {
        match self.read.recv_timeout(wait) {
            Ok(read) => Ok(read),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(self),
            Err(mpsc::RecvTimeoutError::Disconnected) => match self.thread.join() {
                Err(panic) => std::panic::resume_unwind(panic),
                Ok(()) => panic!("the viewer's read thread ended without its read"),
            },
        }
    }
}

/// The open session's reload, once its refresh finished: the viewer shows it
/// on the next frame, or once the read of its copy arrives. One reload runs
/// at a time, from its read until its rows show: a newer read would stop the
/// render of a reload's rows.
pub(super) enum PendingReload {
    /// A refresh's reload whose read starts once the previous reload's rows
    /// show ([`App::start_or_show_queued_reload`]).
    Queued(Box<ReloadedSession>),
    /// A file opened directly, already parsed, or a row without an address in
    /// the cache.
    Ready(Box<ReloadedSession>),
    /// At most one read runs: a newer refresh finishing meanwhile is
    /// `queued`, and its read starts once this one's rows show.
    Reading {
        read: ViewerRead<ReloadRead>,
        queued: Option<Box<ReloadedSession>>,
    },
    /// A read's tail that arrived while a render shared the shown
    /// conversation. The view puts it after the entries it keeps on the
    /// first pass when nothing else shares the conversation. A newer refresh
    /// finishing meanwhile is `queued`.
    WaitingToExtend {
        tail: Box<ReloadedConversation>,
        queued: Option<Box<ReloadedSession>>,
    },
}

/// A reload ready to show, and the newer refresh's row to read once its
/// rows show.
pub(super) struct ReadyReload {
    pub(super) arrived: ArrivedReload,
    pub(super) queued: Option<Box<ReloadedSession>>,
}

pub(super) enum ArrivedReload {
    /// A read that arrived, or a file opened directly as parsed.
    Read(Box<ReloadRead>),
    /// A tail that waited for the shown conversation.
    WaitingTail(Box<ReloadedConversation>),
}

impl PendingReload {
    /// `reloaded`, reading its copy in `cache` when it has one: the tail
    /// after the entries equal to the shown copy's, by `shown_hashes`, or
    /// the whole copy without them.
    fn start(
        reloaded: Box<ReloadedSession>,
        cache: InteractiveCache,
        shown_hashes: Option<Arc<EntryHashes>>,
    ) -> Self {
        if reloaded.parsed.is_some() {
            return Self::Ready(reloaded);
        }
        let Some(address) = reloaded.address.clone() else {
            return Self::Ready(reloaded);
        };
        Self::Reading {
            read: ViewerRead::start(move || {
                let copy =
                    ReloadedCopy::read(&cache, &address, &reloaded.publication, shown_hashes);
                (*reloaded, Some(copy))
            }),
            queued: None,
        }
    }

    /// This reload followed by `newer`, a later refresh's: a read running or
    /// a tail waiting stays with `newer` queued; otherwise `newer` replaces
    /// it.
    fn followed_by(self, newer: Box<ReloadedSession>) -> Self {
        match self {
            Self::Queued(_) | Self::Ready(_) => Self::Queued(newer),
            Self::Reading { read, .. } => Self::Reading {
                read,
                queued: Some(newer),
            },
            Self::WaitingToExtend { tail, .. } => Self::WaitingToExtend {
                tail,
                queued: Some(newer),
            },
        }
    }

    /// The reload and the row queued behind it, once its read arrives within
    /// `wait`; `Err(self)` while it runs or is queued. A waiting tail is
    /// returned at once.
    pub(super) fn finish(self, wait: Duration) -> Result<ReadyReload, Self> {
        match self {
            Self::Queued(_) => Err(self),
            Self::Ready(reloaded) => Ok(ReadyReload {
                arrived: ArrivedReload::Read(Box::new((*reloaded, None))),
                queued: None,
            }),
            Self::Reading { read, queued } => match read.finish(wait) {
                Ok(read) => Ok(ReadyReload {
                    arrived: ArrivedReload::Read(Box::new(read)),
                    queued,
                }),
                Err(read) => Err(Self::Reading { read, queued }),
            },
            Self::WaitingToExtend { tail, queued } => Ok(ReadyReload {
                arrived: ArrivedReload::WaitingTail(tail),
                queued,
            }),
        }
    }

    pub(super) fn is_reading(&self) -> bool {
        matches!(self, Self::Reading { .. })
    }

    pub(super) fn is_waiting_to_extend(&self) -> bool {
        matches!(self, Self::WaitingToExtend { .. })
    }
}

/// A finished refresh's read of the open session.
enum OpenSessionRead {
    Listed(Box<ReloadedSession>),
    /// Gone or empty, with the status that names which.
    Gone(&'static str),
    /// The read or the whole refresh failed, with the status to show.
    Failed(String),
    /// A list refresh read the title kept beside the transcript without
    /// reading the session again. The list's row shows the title once the
    /// list applies the refresh.
    Retitled(SessionTitle),
}

impl OpenSessionRead {
    /// `finished`'s read of the session `state` shows; `None` when it read
    /// neither that session nor its title.
    fn in_finished(finished: &FinishedRefresh, state: &ViewState) -> Option<Self> {
        let path = state.conversation_path.as_path();
        match finished {
            FinishedRefresh::Failed(error) => Some(Self::refresh_failed(error)),
            FinishedRefresh::Reads(reads) => {
                let read = reads.iter().find(|read| read.path == path)?;
                if let Some(failure) = &read.write_failure {
                    return Some(Self::refresh_failed(&failure.error));
                }
                Some(match &read.read {
                    SessionRead::Listed(row) => Self::listed(row),
                    SessionRead::Missing => Self::Gone("Session not found"),
                    SessionRead::Empty(_) => Self::Gone("Session is empty"),
                    SessionRead::Failed(..) | SessionRead::NotCached => Self::read_failed(),
                })
            }
            FinishedRefresh::Changes(changes) => {
                if let Some(updated) = changes
                    .updated
                    .iter()
                    .find(|updated| updated.row.path == path)
                {
                    return Some(match updated.next.write_error() {
                        Some(error) => Self::refresh_failed(error),
                        None => Self::listed(&updated.row),
                    });
                }
                if changes.removed.iter().any(|removed| removed == path) {
                    return Some(Self::Gone("Session not found"));
                }
                if let Some(kept) = changes.kept.iter().find(|kept| kept.path == path) {
                    return Some(match kept.next.write_error() {
                        Some(error) => Self::refresh_failed(error),
                        None => Self::read_failed(),
                    });
                }
                let (Some(source), Some(session_id)) =
                    (state.conversation_source, &state.session_id)
                else {
                    return None;
                };
                changes
                    .external_title_of(source, session_id)
                    .map(|title| Self::Retitled(title.clone()))
            }
        }
    }

    /// A refresh that failed with `error`, as a whole or at its write to the
    /// cache: the viewer keeps the copy it shows.
    fn refresh_failed(error: impl std::fmt::Display) -> Self {
        Self::Failed(format!("Refresh failed: {error}"))
    }

    fn listed(row: &Conversation) -> Self {
        Self::Listed(Box::new(ReloadedSession {
            publication: row.publication.clone(),
            copy: CopyIdentity::of(row),
            session_id: Some(row.session_id.clone()),
            row: Some(HeaderRow::of(row)),
            external_title: row.external_title.clone(),
            address: row.cache_address.clone(),
            parsed: None,
        }))
    }

    fn read_failed() -> Self {
        Self::Failed(SESSION_READ_FAILED.to_owned())
    }
}

/// The status of a refresh that could not read the open session.
pub(super) const SESSION_READ_FAILED: &str = "Refresh failed: the session could not be read";

/// The status of a copy of a message, block or item without text.
pub(super) const NO_TEXT_TO_COPY: &str = "No text content in this message";

impl App {
    /// Open the selected session at once, reading and rendering it on this
    /// thread; the event loop defers through `request_open` and
    /// `complete_pending_open` instead.
    #[cfg(test)]
    pub fn enter_view_mode(&mut self, frame_width: usize) {
        let Some(selected) = self.selected else {
            return;
        };
        let Some(&conv_idx) = self.filtered.get(selected) else {
            return;
        };
        let row = OpenedRow::of(&self.conversations[conv_idx], None);
        let read = row.read(&self.interactive_cache());
        let state = self.take_opened_view(row, read, None, frame_width);
        let options = self.view_render_options(&state);
        let rendered =
            crate::tui::viewer::render_parsed_conversation(&state.parsed_conversation, &options);
        self.app_mode = AppMode::View(state);
        // A first render shows from the top whatever the viewport's height.
        self.show_render(0, ArrivedRows::Whole(rendered), options);
    }

    /// The viewer's state for `row`, from `read`, the viewer's read of its
    /// copy, with its render requested of `viewer-render` at `frame_width`.
    /// [`Self::receive_view_render`] shows the viewer once its rows arrive,
    /// at the first stop of `carried`, the search the open carries.
    pub(super) fn request_opened_view_rows(
        &mut self,
        (row, read, carried): RowRead,
        frame_width: usize,
    ) -> ViewState {
        let now = self.clock().now();
        let mut state = self.take_opened_view(row, read, carried, frame_width);
        let options = self.view_render_options(&state);
        request_render(
            &mut self.viewer_render,
            &mut state,
            options,
            RowsToRender::Whole,
            now,
        );
        state
    }

    /// The viewer's state for `row`, from `read`, before any render: without
    /// rows, at the top, nothing focused. Its first render's rows show from
    /// the top, the first message focused ([`Self::show_render`]), then the
    /// view goes to the first stop of `carried`. Records the read's next
    /// step.
    fn take_opened_view(
        &mut self,
        row: OpenedRow,
        read: Option<InteractiveRead<ViewedConversation>>,
        carried: Option<OpeningSearch>,
        frame_width: usize,
    ) -> ViewState {
        let OpenedRow {
            path,
            source,
            session_id,
            publication,
            cache_address,
            external_title,
            header,
            carried: _,
        } = row;
        let copy = match read {
            Some(read) => self.take_viewer_read(&path, read, ReadCause::UserAction),
            None => ViewerCopy::missing(),
        };
        let mut state = ViewState::initial(
            path,
            Some(source),
            Some(session_id),
            self.tool_display,
            self.show_thinking,
        );
        state.cache_address = cache_address;
        state.publication = publication;
        state.header = Some(header);
        state.is_copy_missing = copy.entries.is_none();
        if let Some(conversation) = copy.entries {
            state.replace_conversation(conversation, copy.identity, copy.entry_hashes);
        }
        state.show_timing = self.show_timing;
        state.frame_width = frame_width;
        state.show_copy_header_and_adopt(copy.row, external_title.as_ref(), copy.adopted);
        if let Some(carried) = carried {
            state.open_carried_search(carried);
        }
        state
    }

    /// `read`, the viewer's read of the session at `path` for `cause`, with
    /// its next step recorded.
    fn take_viewer_read(
        &mut self,
        path: &std::path::Path,
        read: InteractiveRead<ViewedConversation>,
        cause: ReadCause,
    ) -> ViewerCopy<Arc<ParsedConversation>> {
        ViewerCopy::of(self.take_interactive(path, read, cause), |viewed| {
            (
                Arc::new(viewed.conversation),
                viewed.entry_hashes,
                viewed.row,
            )
        })
    }

    /// `read`, a reload's read of the session at `path` after its refresh
    /// finished, with its next step recorded.
    fn take_reload_read(
        &mut self,
        path: &std::path::Path,
        read: InteractiveRead<RereadConversation>,
    ) -> ViewerCopy<ReloadedEntries> {
        let copy = self.take_interactive(path, read, ReadCause::FinishedRefresh);
        ViewerCopy::of(copy, |reread| match reread {
            RereadConversation::Whole(viewed) => {
                let viewed = *viewed;
                (
                    ReloadedEntries::Whole(Arc::new(viewed.conversation)),
                    viewed.entry_hashes,
                    viewed.row,
                )
            }
            RereadConversation::Tail(viewed) => (
                ReloadedEntries::Tail(viewed.tail),
                viewed.entry_hashes,
                viewed.row,
            ),
        })
    }

    /// Ask for the open session to be read again (`Ctrl+R`): through a
    /// session refresh, or, for a file opened directly outside every
    /// provider's session roots, through the background worker's read of it.
    pub(super) fn request_open_session_refresh(&mut self) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        if self.store.refuses_session_refreshes() {
            self.direct_file_read
                .get_or_insert(super::DirectFileJob::Requested);
            return;
        }
        let path = state.conversation_path.clone();
        self.store.request_session_refresh(&path);
    }

    /// The open session's path as path display (`p`) and path copy (`Y`)
    /// show it: a file opened directly as the user typed it.
    pub(super) fn open_session_path_text(&self) -> Option<String> {
        let AppMode::View(state) = &self.app_mode else {
            return None;
        };
        let path = self
            .opened_file_typed_path
            .as_ref()
            .unwrap_or(&state.conversation_path);
        Some(path.display().to_string())
    }

    /// True while the open session's refresh waits, runs or awaits another
    /// refresh, until the viewer shows its reload's rows, and while the
    /// background worker reads the file opened directly.
    pub fn is_open_session_updating(&self) -> bool {
        match &self.app_mode {
            AppMode::View(state) => {
                self.direct_file_read.is_some() || self.is_reload_pending(state)
            }
            AppMode::List => false,
        }
    }

    /// True while the open session's refresh waits, runs or awaits another
    /// refresh, until the viewer shows its reload's rows.
    fn is_reload_pending(&self, state: &ViewState) -> bool {
        self.store.is_refresh_pending(&state.conversation_path)
            || self.pending_view_reload.is_some()
            || state.awaits_reload_rows()
    }

    /// The open session's pending refresh as the viewer labels it; `None`
    /// while no refresh of it is pending. A refresh awaiting another
    /// rearview's refresh, or running while its job waits for another
    /// rearview, is that rearview's activity.
    pub(super) fn open_session_status(&self) -> Option<OpenSessionStatus> {
        let AppMode::View(state) = &self.app_mode else {
            return None;
        };
        if !self.is_open_session_updating() {
            return None;
        }
        let path = &state.conversation_path;
        let another_rearview = self.store.another_rearview_awaited_by(path).or_else(|| {
            self.cache_wait
                .filter(|_| self.store.is_in_running_session_refresh(path))
        });
        Some(match another_rearview {
            Some(activity) => OpenSessionStatus::AnotherRearview(activity),
            None if state.is_copy_missing => OpenSessionStatus::Loading,
            None => OpenSessionStatus::Updating,
        })
    }

    /// When the newest finished refresh read the open session: queue reading
    /// it again from the cache ([`Self::queue_open_session_reload`]); leave
    /// the viewer for a session that is gone or empty, or report the failed
    /// read.
    /// The list applies the refresh itself once the viewer closes. A file
    /// opened directly keeps the viewer when it is gone or empty.
    pub(super) fn follow_open_session(&mut self) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        if let Some(read) = self
            .store
            .newest_finished()
            .and_then(|finished| OpenSessionRead::in_finished(finished, state))
        {
            self.follow_open_session_read(read);
        }
    }

    /// Follow each finished refresh the list has not applied yet, oldest
    /// first, as [`Self::follow_open_session`] follows a refresh finishing in
    /// the viewer, until one leaves the viewer. Call it once an open shows
    /// its viewer: the list doesn't apply refreshes while an open is pending.
    pub(super) fn follow_unapplied_refreshes(&mut self) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        let reads: Vec<OpenSessionRead> = self
            .store
            .finished_refreshes()
            .filter_map(|finished| OpenSessionRead::in_finished(finished, state))
            .collect();
        for read in reads {
            if !matches!(self.app_mode, AppMode::View(_)) {
                return;
            }
            self.follow_open_session_read(read);
        }
    }

    /// Follow `read`, a finished refresh's read of the open session.
    fn follow_open_session_read(&mut self, read: OpenSessionRead) {
        match read {
            OpenSessionRead::Listed(reloaded) => self.queue_open_session_reload(reloaded),
            OpenSessionRead::Gone(status) => {
                self.deferred_copy = None;
                if !self.single_file_mode {
                    self.exit_view_mode();
                }
                self.set_status(status.to_owned());
            }
            OpenSessionRead::Failed(status) => {
                self.set_status(status);
                self.run_deferred_copy();
            }
            OpenSessionRead::Retitled(title) => {
                if let AppMode::View(state) = &mut self.app_mode {
                    state.show_retitled(&title);
                }
            }
        }
    }

    /// Queue `reloaded`, a finished refresh's reload of the open session,
    /// behind the pending reload, which it replaces unless that one's read
    /// runs, and start it once the viewer awaits no reload's rows.
    pub(super) fn queue_open_session_reload(&mut self, reloaded: Box<ReloadedSession>) {
        self.pending_view_reload = Some(match self.pending_view_reload.take() {
            Some(pending) => pending.followed_by(reloaded),
            None => PendingReload::Queued(reloaded),
        });
        self.start_or_show_queued_reload();
    }

    /// Once the viewer awaits no reload's rows, show the queued reload at
    /// once when it is the refresh of an unchanged shown copy, or
    /// start its read otherwise. A read arriving during a reload's render
    /// would stop it, and on a live session the next refresh can finish
    /// before a large render does, so the rows would never show.
    pub(super) fn start_or_show_queued_reload(&mut self) {
        if matches!(&self.app_mode, AppMode::View(state) if state.awaits_reload_rows()) {
            return;
        }
        let now = self.clock().now();
        match self.pending_view_reload.take() {
            Some(PendingReload::Queued(reloaded)) => {
                if let AppMode::View(state) = &mut self.app_mode
                    && reloaded.is_copy_of(state)
                {
                    state.show_row_over_its_copy(*reloaded, now);
                } else {
                    let shown_hashes = match &self.app_mode {
                        AppMode::View(state) => state.hashes_for_tail_read(),
                        AppMode::List => None,
                    };
                    self.pending_view_reload = Some(PendingReload::start(
                        reloaded,
                        self.interactive_cache(),
                        shown_hashes,
                    ));
                }
            }
            pending => self.pending_view_reload = pending,
        }
    }

    /// Read `reloaded`'s whole copy, in place of a read that compared its
    /// copy with other hashes than the view's. The reload queued behind it
    /// stays queued.
    fn read_whole_copy_again(&mut self, reloaded: ReloadedSession) {
        let queued = self.take_queued_reload();
        let reading = PendingReload::start(Box::new(reloaded), self.interactive_cache(), None);
        self.pending_view_reload = Some(match queued {
            Some(queued) => reading.followed_by(queued),
            None => reading,
        });
    }

    /// The refresh's row queued for a read once the arrived reload's rows
    /// show, taken out of the pending reload.
    fn take_queued_reload(&mut self) -> Option<Box<ReloadedSession>> {
        match self.pending_view_reload.take() {
            Some(PendingReload::Queued(queued)) => Some(queued),
            pending => {
                self.pending_view_reload = pending;
                None
            }
        }
    }

    /// Show the open session again after its refresh finished, as `reloaded`
    /// lists it, from `read`, the viewer's read of its copy, or the file
    /// opened directly as parsed, keeping the reader's place, once its rows
    /// arrive. The first read of a file opened directly shows from the top,
    /// as an open does. A copy asked for meanwhile runs once nothing more is
    /// pending.
    ///
    /// A read that compared its copy with other hashes than the view's is
    /// dropped, and the whole copy is read in its place: its tail follows
    /// other entries than the view keeps.
    pub(super) fn reload_open_session(
        &mut self,
        reloaded: ReloadedSession,
        read: Option<ReloadedCopy>,
    ) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        if let Some(compared) = read.as_ref().and_then(|copy| copy.compared_with.as_ref())
            && !state
                .entry_hashes
                .as_ref()
                .is_some_and(|shown| Arc::ptr_eq(shown, compared))
        {
            return self.read_whole_copy_again(reloaded);
        }
        let path = state.conversation_path.clone();
        let is_first_read_of_opened_file = self.single_file_mode && state.is_copy_missing;
        let copy = match (reloaded.parsed, read) {
            (Some(conversation), _) => ViewerCopy::parsed(conversation),
            (None, Some(copy)) => self.take_reload_read(&path, copy.reread),
            (None, None) => ViewerCopy::missing(),
        };
        if let AppMode::View(state) = &mut self.app_mode {
            state.cache_address = reloaded.address;
        }
        if let Some(entries) = copy.entries {
            let header = ReloadedHeader {
                row: reloaded.row,
                external_title: reloaded.external_title,
                publication: reloaded.publication,
                adopted: copy.adopted,
            };
            match entries {
                ReloadedEntries::Whole(conversation) if is_first_read_of_opened_file => {
                    if let AppMode::View(state) = &mut self.app_mode {
                        state.replace_conversation(conversation, copy.identity, copy.entry_hashes);
                        state.show_reloaded_row(header, copy.row);
                        state.session_id = reloaded.session_id;
                        state.rows_read = RowsRead::BeforeFirstRead;
                    }
                    self.request_view_render();
                }
                entries => {
                    self.show_reloaded_conversation(Box::new(ReloadedConversation {
                        entries,
                        copy: copy.identity,
                        entry_hashes: copy.entry_hashes,
                        header,
                        copy_row: copy.row,
                        session_id: reloaded.session_id,
                    }));
                }
            }
        }
        self.run_deferred_copy();
    }

    /// True when a copy or export of the open session waits for its
    /// pending refresh, or, for a file opened directly outside every
    /// session root, for a reload's rows: the copy reads the newest read,
    /// and until then the rows show an earlier one.
    pub(super) fn defers_copy(&self) -> bool {
        let AppMode::View(state) = &self.app_mode else {
            return false;
        };
        state.awaits_reload_rows()
            || (!self.store.refuses_session_refreshes() && self.is_open_session_updating())
    }

    /// Run the copy or export asked for while the open session's refresh
    /// was pending, once no refresh or reload of the open session is
    /// pending and a reload's rows show. An export whose copy is still out
    /// of date or missing reports the failed read.
    fn run_deferred_copy(&mut self) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        if self.is_reload_pending(state) {
            return;
        }
        match self.deferred_copy.take() {
            Some(DeferredCopy::Export {
                option,
                to_clipboard,
            }) => match self.current_export_entries(ReadCause::FinishedRefresh) {
                Some(entries) => self.export_now(option, to_clipboard, Some(entries)),
                None => self.set_status(SESSION_READ_FAILED.to_owned()),
            },
            Some(DeferredCopy::Focused { viewport_height }) => {
                self.copy_focused_now(viewport_height);
            }
            None => {}
        }
    }

    pub fn exit_view_mode(&mut self) {
        self.stop_view_search();
        if let Some(worker) = &self.viewer_render {
            worker.stop();
        }
        self.app_mode = AppMode::List;
        self.pending_view_reload = None;
        self.deferred_copy = None;
    }

    /// Open the search line (`/`) with the current query for editing.
    pub(super) fn start_view_search(&mut self) {
        if let AppMode::View(ref mut state) = self.app_mode {
            state.search_mode = ViewSearchMode::Typing;
        }
    }

    /// Close the search (`Esc`), clearing its query and stops. The blocks
    /// its stops revealed stay shown.
    pub(super) fn clear_view_search(&mut self) {
        self.stop_view_search();
        if let AppMode::View(ref mut state) = self.app_mode {
            state.search_mode = ViewSearchMode::Off;
            state.search_query.clear();
            state.search_stops = ViewStops::default();
            state.current_stop_rows = None;
            state.reveal = None;
        }
    }

    /// Stop the viewer's running or paused search; its stops aren't shown.
    fn stop_view_search(&mut self) {
        if let Some(worker) = &self.viewer_search {
            worker.stop();
        }
        if let AppMode::View(ref mut state) = self.app_mode {
            state.pending_search = None;
        }
    }

    pub(super) fn clear_view_search_query(&mut self) -> bool {
        if let AppMode::View(ref mut state) = self.app_mode
            && !state.search_query.is_empty()
        {
            state.search_query.clear();
            self.schedule_view_search();
            return true;
        }
        false
    }

    pub(super) fn delete_view_search_word_backwards(&mut self) {
        if let AppMode::View(ref mut state) = self.app_mode {
            let trimmed = state.search_query.trim_end();
            if let Some(last_space) = trimmed.rfind(|c: char| c.is_whitespace()) {
                state.search_query.truncate(last_space + 1);
            } else {
                state.search_query.clear();
            }
        }
        self.schedule_view_search();
    }

    pub(super) fn push_view_search_char(&mut self, c: char) {
        if let AppMode::View(ref mut state) = self.app_mode {
            state.search_query.push(c);
        }
        self.schedule_view_search();
    }

    pub(super) fn backspace_view_search(&mut self) {
        if let AppMode::View(ref mut state) = self.app_mode {
            state.search_query.pop();
        }
        self.schedule_view_search();
    }

    /// Add or remove the `"` in front of the query (`Shift+Tab`), switching
    /// between words and exact text. An open search runs again at once.
    pub(super) fn toggle_view_search_exact(&mut self) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        if state.search_mode == ViewSearchMode::Off {
            return;
        }
        QueryKind::toggle(&mut state.search_query);
        let is_active = state.search_mode == ViewSearchMode::Active;
        self.schedule_view_search();
        if is_active {
            self.send_query_search();
        }
    }

    /// Confirm (`Enter`) in the search line: the search stays open on its
    /// stops, without any too (`0/0`); an empty query closes it. A paused
    /// search starts at once.
    pub(super) fn commit_view_search(&mut self) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        if state.search_query.is_empty() {
            state.search_mode = ViewSearchMode::Off;
            return;
        }
        state.search_mode = ViewSearchMode::Active;
        if matches!(state.pending_search, Some(PendingViewSearch::Paused { .. })) {
            self.send_query_search();
        }
    }

    /// Clear the edited query's stops, and schedule its search for the end
    /// of the pause after typing (`VIEW_SEARCH_PAUSE`). An empty query isn't
    /// searched.
    fn schedule_view_search(&mut self) {
        let due = self.clock().now() + VIEW_SEARCH_PAUSE;
        self.stop_view_search();
        if let AppMode::View(state) = &mut self.app_mode {
            state.search_stops = ViewStops::default();
            state.current_stop_rows = None;
            state.reveal = None;
            state.pending_search =
                (!state.search_query.is_empty()).then_some(PendingViewSearch::Paused { due });
        }
    }

    /// Send the viewer's paused search once the pause after typing has
    /// passed.
    pub(crate) fn send_due_view_search(&mut self) {
        let now = self.clock().now();
        if let AppMode::View(state) = &self.app_mode
            && let Some(PendingViewSearch::Paused { due }) = state.pending_search
            && now >= due
        {
            self.send_query_search();
        }
    }

    /// Send the search of the query: when its stops arrive, the view goes to
    /// the first stop, unless the view moved while the search ran.
    fn send_query_search(&mut self) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        let from = ViewSpot::of(state);
        self.send_view_search(StopsArrival::AtFirstStop { from });
    }

    /// Send the search of the conversation's texts for the view's query to
    /// the viewer's search thread, superseding the running search. Texts
    /// not built yet, or replaced by a reload, are built there first.
    fn send_view_search(&mut self, arrival: StopsArrival) {
        let started = self.clock().now();
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        let texts = match (&state.stop_texts, state.stop_texts_changed_from) {
            (Some(texts), None) => SearchedTexts::Built(Arc::clone(texts)),
            // The search takes the texts to build them again in place, and
            // returns them with its stops.
            (_, changed_from) => SearchedTexts::ToBuild {
                conversation: Arc::clone(&state.parsed_conversation),
                texts: state.stop_texts.take(),
                first_changed: changed_from.unwrap_or(0),
            },
        };
        let worker = self
            .viewer_search
            .get_or_insert_with(super::viewer_search::ViewerSearchWorker::spawn);
        worker.search(texts, state.search_query.clone());
        state.pending_search = Some(PendingViewSearch::Running { started, arrival });
    }

    /// True while the viewer's search is paused or running.
    pub fn is_view_search_pending(&self) -> bool {
        matches!(&self.app_mode, AppMode::View(state) if state.pending_search.is_some())
    }

    /// Show the stops of the viewer's running search once they arrive,
    /// waiting up to `wait` for them, in a viewport `viewport_height` rows
    /// high. Stops of an older search, or of a search the view stopped, are
    /// dropped. A panic on the search's thread resumes here.
    pub(crate) fn receive_view_search_results(&mut self, viewport_height: usize, wait: Duration) {
        let Some(found) = self
            .viewer_search
            .as_mut()
            .and_then(|worker| worker.newest_found(wait))
        else {
            return;
        };
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        let Some(PendingViewSearch::Running { arrival, .. }) = &state.pending_search else {
            return;
        };
        let arrival = arrival.clone();
        state.pending_search = None;
        let mut stops = ViewStops::of(&found.texts, &found.stops);
        state.stop_texts = Some(found.texts);
        state.stop_texts_changed_from = None;
        state.current_stop_rows = None;
        match arrival {
            StopsArrival::AtFirstStop { from } => {
                stops.position = StopPosition::On(stops.first_index);
                state.search_stops = stops;
                if from == ViewSpot::of(state) && !state.search_stops.stops.is_empty() {
                    self.show_current_stop(viewport_height);
                }
            }
            StopsArrival::KeepsPosition { kept } => {
                stops.position = stops.position_from(kept.as_ref());
                state.search_stops = stops;
                self.continue_stop_reveal(viewport_height);
            }
        }
    }

    pub(super) fn next_search_stop(&mut self, viewport_height: usize) {
        self.step_search_stop(viewport_height, ViewStops::next_index);
    }

    pub(super) fn prev_search_stop(&mut self, viewport_height: usize) {
        self.step_search_stop(viewport_height, ViewStops::previous_index);
    }

    /// Move to the stop `step` gives from the search's position, and show
    /// it.
    fn step_search_stop(&mut self, viewport_height: usize, step: fn(&ViewStops) -> Option<usize>) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        let Some(index) = step(&state.search_stops) else {
            return;
        };
        state.search_stops.position = StopPosition::On(index);
        self.show_current_stop(viewport_height);
    }

    /// Show the current stop: its block shown first (see
    /// [`Self::continue_stop_reveal`]), then its line scrolled onto the
    /// screen and its message focused.
    fn show_current_stop(&mut self, viewport_height: usize) {
        if let AppMode::View(state) = &mut self.app_mode {
            state.current_stop_rows = None;
            state.reveal = Some(StopReveal::default());
        }
        self.continue_stop_reveal(viewport_height);
    }

    /// Take the next step showing the current stop once the shown rows are
    /// the newest render's, and find the rows of its line again after a
    /// render. Each step that changes the rows returns and waits for them:
    ///
    /// 1. With thinking hidden, a thinking block, sub-agent message or recap
    ///    is revealed, and the conversation renders again. A sub-agent's
    ///    result is revealed with its call. When the entry was inside an
    ///    expanded tool run, the part of the run after it expands too, once
    ///    rendered.
    /// 2. A collapsed tool run containing the stop expands.
    /// 3. A truncated block containing the stop shows whole, unless its
    ///    shown rows contain the stop's line.
    /// 4. The view scrolls to the stop's line and focuses its message, and
    ///    its call when the stop is in one.
    ///
    /// On the first rows of an open at a passage without a stop, the view
    /// scrolls to the passage start's block ([`Self::show_passage_start`]).
    /// When the start names a line that a truncated output's shown rows
    /// don't contain, the output shows whole, and once it renders the view
    /// scrolls the line onto the screen.
    pub(crate) fn continue_stop_reveal(&mut self, viewport_height: usize) {
        if self.is_view_render_pending() {
            return;
        }
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        if let Some(start) = state.passage_start.take()
            && let Some(shown) = PassageStartRows::of(state, start)
        {
            Self::show_passage_start(state, &shown, viewport_height);
            if shown.line == PassageLineRows::Hidden
                && let Some(id) = truncated_block_id(state, &shown.area)
            {
                state.passage_start = Some(start);
                if self.expand_then_continue(BTreeSet::from([id]), viewport_height) {
                    return;
                }
            }
        }
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        let Some(stop) = state.search_stops.current_stop().cloned() else {
            state.reveal = None;
            return;
        };
        let Some(reveal) = state.reveal else {
            if state.current_stop_rows.is_none() {
                Self::find_current_stop_rows(state);
            }
            return;
        };
        if !state.show_thinking && reveal_hidden_with_thinking(state, &stop) {
            let expands_run_after = run_message_containing(state, stop.place.entry_index)
                .is_some_and(|(_, id)| state.expanded_tool_outputs.contains(&id));
            state.reveal = Some(StopReveal { expands_run_after });
            return self.request_view_render();
        }
        let mut ids = BTreeSet::new();
        if reveal.expands_run_after {
            state.reveal = Some(StopReveal::default());
            ids.extend(run_part_after(state, stop.place.entry_index));
        }
        let query = StopQuery::parse(&state.search_query);
        let finder = query.finder();
        let mut shown_line = None;
        match run_message_containing(state, stop.place.entry_index) {
            Some((_, id)) if !state.expanded_tool_outputs.contains(&id) => {
                ids.insert(id);
            }
            _ => {
                let area = stop_area(state, &stop);
                let line_rows = area
                    .as_ref()
                    .and_then(|area| stop_line_in(state, area, &finder));
                if let Some(area) = &area
                    && line_rows.is_none()
                    && let Some(id) = truncated_block_id(state, area)
                {
                    // Show the block on this frame; its line shows once the
                    // block renders whole.
                    state.current_stop_rows = Some(current_stop_rows(Some(area), None));
                    Self::scroll_to_current_stop(state, area, viewport_height, &finder);
                    ids.insert(id);
                }
                shown_line = Some((area, line_rows));
            }
        }
        if self.expand_then_continue(ids, viewport_height) {
            return;
        }
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        state.reveal = None;
        let (area, line_rows) = shown_line.unwrap_or_else(|| {
            let area = stop_area(state, &stop);
            let line_rows = area
                .as_ref()
                .and_then(|area| stop_line_in(state, area, &finder));
            (area, line_rows)
        });
        state.current_stop_rows = Some(current_stop_rows(area.as_ref(), line_rows));
        if let Some(area) = area {
            Self::scroll_to_current_stop(state, &area, viewport_height, &finder);
        }
    }

    /// Expand each of `ids` not expanded yet, render those outputs again in
    /// place and take the next step of [`Self::continue_stop_reveal`] once
    /// their rows show. False when each of `ids` was expanded already.
    fn expand_then_continue(
        &mut self,
        ids: BTreeSet<ToolOutputId>,
        viewport_height: usize,
    ) -> bool {
        let AppMode::View(state) = &mut self.app_mode else {
            return false;
        };
        let ids: BTreeSet<ToolOutputId> = ids
            .into_iter()
            .filter(|id| state.expanded_tool_outputs.insert(id.clone()))
            .collect();
        if ids.is_empty() {
            return false;
        }
        self.schedule_toggled_outputs_render(&ids);
        if !self.is_view_render_pending() {
            self.continue_stop_reveal(viewport_height);
        }
        true
    }

    /// Scroll the first row of `shown`'s block to the top, as a stop's
    /// block shows ([`stop_area`]), and focus its message and its call. A
    /// metadata row's block is the rows between the messages around it, and
    /// doesn't focus a message. When `shown`'s line is below the screen,
    /// scroll on until it shows at the bottom.
    fn show_passage_start(state: &mut ViewState, shown: &PassageStartRows, viewport_height: usize) {
        let area = &shown.area;
        let top = match &shown.line {
            PassageLineRows::Shown(rows) if rows.end > area.rows.start + viewport_height => {
                rows.end - viewport_height
            }
            _ => area.rows.start,
        };
        state.scroll_offset = top.min(state.total_lines.saturating_sub(viewport_height));
        if let Some(message) = area.message {
            state.message_nav_active = true;
            state.focus = Some(Focus {
                call_index: area.call,
                ..Focus::message(message)
            });
        }
    }

    /// Record the rows of the current stop's line in the shown rows, without
    /// moving the view: a render keeps the reader's place.
    fn find_current_stop_rows(state: &mut ViewState) {
        let Some(stop) = state.search_stops.current_stop() else {
            return;
        };
        let query = StopQuery::parse(&state.search_query);
        let area = stop_area(state, stop);
        let line_rows = area
            .as_ref()
            .and_then(|area| stop_line_in(state, area, &query.finder()));
        state.current_stop_rows = Some(current_stop_rows(area.as_ref(), line_rows));
    }

    /// Scroll the rows of the current stop's line, from its first coloured
    /// term to its last, onto the screen, with the first row of `area`'s
    /// message, or else the line's first row, above them where they fit.
    /// Focus the message and the call, for a stop in a message.
    fn scroll_to_current_stop(
        state: &mut ViewState,
        area: &StopArea,
        viewport_height: usize,
        finder: &StopFinder<'_>,
    ) {
        let Some(line_rows) = state.current_stop_rows.clone() else {
            return;
        };
        let terms = term_highlights(
            &state.rendered_lines,
            line_rows.clone(),
            row_content_column(state.show_timing),
            finder,
        );
        let shown = match (terms.first(), terms.last()) {
            (Some(first), Some(last)) => first.row..last.row + 1,
            _ => line_rows.clone(),
        };
        let message_start = area
            .message
            .and_then(|message| state.message_ranges.get(message))
            .map_or(line_rows.start, |message| message.start_line);
        let top = [message_start, line_rows.start]
            .into_iter()
            .find(|&top| shown.end.saturating_sub(top) <= viewport_height)
            .unwrap_or(shown.start);
        let max_scroll = state.total_lines.saturating_sub(viewport_height);
        let viewport = state.scroll_offset..state.scroll_offset + viewport_height;
        if !viewport.contains(&shown.start) || shown.end > viewport.end {
            state.scroll_offset = top.min(max_scroll);
        }
        if let Some(message) = area.message {
            state.message_nav_active = true;
            state.focus = Some(Focus {
                call_index: area.call,
                ..Focus::message(message)
            });
        }
    }

    pub(super) fn toggle_view_tools(&mut self) {
        if let AppMode::View(ref mut state) = self.app_mode {
            state.tool_display = state.tool_display.next();
            self.tool_display = state.tool_display;
            self.request_view_render();
        }
    }

    pub(super) fn toggle_view_thinking(&mut self) {
        if let AppMode::View(ref mut state) = self.app_mode {
            state.show_thinking.toggle();
            self.show_thinking = state.show_thinking;
            self.request_view_render();
        }
    }

    pub(super) fn toggle_view_timing(&mut self) {
        if let AppMode::View(ref mut state) = self.app_mode {
            state.show_timing.toggle();
            self.show_timing = state.show_timing;
            self.request_view_render();
        }
    }

    /// Show `reloaded`, the open session read again, where the reader was,
    /// once its rows arrive (see [`Self::show_render`]). Expanded rows stay
    /// expanded where their entry is still there. The header shows the
    /// catalogue row of the copy read, or the refreshed row without it, at
    /// once. The previous reload's rows have shown
    /// ([`Self::start_or_show_queued_reload`]): the shown rows are
    /// `parsed_conversation`'s.
    ///
    /// - A whole read's conversation replaces the shown one, and every row
    ///   renders again.
    /// - A tail is put after the entries the shown conversation keeps, and
    ///   the rows render from the start [`ViewState::rows_after_tail`]
    ///   finds.
    /// - A tail whose conversation a render or a search shares is not put in
    ///   place: the tail waits in `pending_view_reload` for a later pass
    ///   ([`Self::wait_to_extend`]), and this returns false.
    pub(super) fn show_reloaded_conversation(
        &mut self,
        reloaded: Box<ReloadedConversation>,
    ) -> bool {
        let (now, today, zone) = (self.clock().now(), self.today(), self.clock().zone());
        let AppMode::View(state) = &mut self.app_mode else {
            return true;
        };
        if matches!(reloaded.entries, ReloadedEntries::Tail(_))
            && Arc::get_mut(&mut state.parsed_conversation).is_none()
        {
            self.wait_to_extend(reloaded);
            return false;
        }
        let ReloadedConversation {
            entries,
            copy,
            entry_hashes,
            header,
            copy_row,
            session_id,
        } = *reloaded;
        let (into_new_read, replaced) = match entries {
            ReloadedEntries::Whole(conversation) => {
                let relocation =
                    EntryRelocation::between(&state.parsed_conversation, &conversation);
                state.parsed_conversation = conversation;
                (relocation, None)
            }
            ReloadedEntries::Tail(tail) => {
                let conversation = Arc::get_mut(&mut state.parsed_conversation)
                    .expect("no render shares the conversation: checked above");
                let replaced = conversation.extend_with(tail);
                let relocation = EntryRelocation::after_extension(conversation, &replaced);
                (relocation, Some(replaced))
            }
        };
        state.shown_copy = copy;
        state.entry_hashes = entry_hashes.map(Arc::new);
        state.expanded_tool_outputs = state
            .expanded_tool_outputs
            .iter()
            .filter_map(|id| into_new_read.tool_output_id(id))
            .collect();
        state.revealed_blocks = std::mem::take(&mut state.revealed_blocks)
            .into_iter()
            .filter_map(|place| {
                Some(StopPlace {
                    entry_index: into_new_read.get(place.entry_index)?,
                    ..place
                })
            })
            .collect();
        state.focus_first_call_of = state
            .focus_first_call_of
            .and_then(|entry| into_new_read.get(entry));
        let options = state.render_options(today, zone);
        let rows_to_render = match &replaced {
            Some(replaced) => state.rows_after_tail(replaced, &options),
            None => RowsToRender::Whole,
        };
        let first_changed = replaced.as_ref().map_or(0, ReplacedEntries::first_changed);
        let relocation = into_new_read.clone();
        state.rows_read = RowsRead::Earlier(into_new_read);
        state.show_reloaded_row(header, copy_row);
        state.session_id = session_id;
        request_render(&mut self.viewer_render, state, options, rows_to_render, now);
        self.search_reloaded_texts(first_changed, &relocation);
        true
    }

    /// Keep `tail` in `pending_view_reload` until nothing else shares the
    /// shown conversation, and stop the render running over it. The render
    /// worker frees its share at the render's next check, or, for a render
    /// that already finished, once the app releases the rows it took. A
    /// search building the conversation's texts, after a reload or on the
    /// first `/`, frees its share once they are built. The reload queued
    /// behind the tail stays queued.
    fn wait_to_extend(&mut self, tail: Box<ReloadedConversation>) {
        if let Some(worker) = &self.viewer_render {
            worker.stop();
        }
        let queued = self.take_queued_reload();
        self.pending_view_reload = Some(PendingReload::WaitingToExtend { tail, queued });
    }

    /// Ask the `viewer-render` thread for a render of the open conversation
    /// with the view's current options, superseding the running render. The
    /// shown rows stay until [`Self::receive_view_render`] shows the new
    /// ones.
    pub(super) fn request_view_render(&mut self) {
        let now = self.clock().now();
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        let options = self.view_render_options(state);
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        request_render(
            &mut self.viewer_render,
            state,
            options,
            RowsToRender::Whole,
            now,
        );
    }

    /// True while a render of the open conversation runs and its rows
    /// haven't shown, or a message waits to render again.
    pub fn is_view_render_pending(&self) -> bool {
        matches!(&self.app_mode, AppMode::View(state)
            if state.pending_render.is_some()
                || !state.entries_to_render_again.is_empty()
                || !state.run_outputs_to_render_again.is_empty())
    }

    /// Schedule the rows of the outputs `ids` of `parsed_conversation` to
    /// render as the expanded set now has them, once the shown rows can
    /// change (see [`Self::render_messages_again`]). An entry that renders
    /// alone is recorded and renders again in place, unless its output
    /// doesn't toggle in the view's modes, such as a tool call in
    /// `tools·all`. In summary mode, any other output is a tool run or an
    /// output inside one: it is recorded, and the run renders again in
    /// place. Outside summary mode, an output that doesn't render alone is
    /// dropped: only a message's outputs toggle, and there a message renders
    /// alone.
    fn schedule_toggled_outputs_render(&mut self, ids: &BTreeSet<ToolOutputId>) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        let options = self.view_render_options(state);
        let mut entries = Vec::new();
        let mut run_outputs = Vec::new();
        for id in ids {
            match entry_rendering_alone(&state.parsed_conversation, &options, id) {
                Some(entry) if id.toggles_alone_in(&options) => entries.push(entry),
                Some(_) => {}
                None if options.tool_display.is_summary() => run_outputs.push(id.clone()),
                None => {}
            }
        }
        if let AppMode::View(state) = &mut self.app_mode {
            state.entries_to_render_again.extend(entries);
            state.run_outputs_to_render_again.extend(run_outputs);
        }
    }

    /// Render each message waiting to render again in place of its rows,
    /// once no render is pending, keeping the reader's place as a whole
    /// render does: each entry waiting, and the tool run whose rows show
    /// each run output waiting. A whole render is requested when the rows
    /// don't have the extent a message rendered in place relies on.
    fn render_messages_again(&mut self, viewport_height: usize) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        let is_any_waiting = !state.entries_to_render_again.is_empty()
            || !state.run_outputs_to_render_again.is_empty();
        if !is_any_waiting || state.pending_render.is_some() {
            return;
        }
        let options = self.view_render_options(state);
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        let place = ViewPlace::of(state, None);
        let lines =
            Arc::get_mut(&mut state.rendered_lines).expect("nothing else shares the shown rows");
        state.current_stop_rows = None;
        let conversation = Arc::clone(&state.parsed_conversation);
        let mut entries = std::mem::take(&mut state.entries_to_render_again);
        // Find each run output's run now: the shown rows are the newest
        // render's.
        entries.extend(
            std::mem::take(&mut state.run_outputs_to_render_again)
                .iter()
                .filter_map(|id| message_showing(lines, &state.message_ranges, id)),
        );
        let mut is_extent_broken = false;
        for entry in entries {
            let shown = ShownRows {
                lines,
                messages: &mut state.message_ranges,
                calls: &mut state.call_ranges,
                detail_calls: &mut state.detail_calls,
            };
            match render_message_in_place(&conversation, &options, shown, entry) {
                MessageInPlace::Replaced(_) | MessageInPlace::Unchanged => {}
                MessageInPlace::ExtentBroken => {
                    is_extent_broken = true;
                    break;
                }
            }
        }
        state.total_lines = lines.len();
        state.index_calls();
        place.restore(state, viewport_height);
        if is_extent_broken {
            state.rows_options = None;
            return self.request_view_render();
        }
        if let Some(rows_options) = &mut state.rows_options {
            rows_options.expanded_tool_outputs = options.expanded_tool_outputs;
        }
    }

    /// Show the newest render's rows once they arrive, waiting up to `wait`
    /// for a finished render. Call it on every pass, with the viewer open or
    /// closed: the `viewer-render` thread starts the next render only once
    /// the finished one is taken and its rows released.
    ///
    /// - A render finished for an earlier request or a closed viewer isn't
    ///   shown.
    /// - The rows no longer shown, or the render's when it isn't shown, are
    ///   sent to the `viewer-render` thread to be freed there.
    /// - Once a reload's rows show, the reload queued behind it starts its
    ///   read.
    /// - Once a pending open's rows arrive, its viewer shows them and follows
    ///   the finished refreshes the list has not applied yet.
    /// - A panic on the `viewer-render` thread resumes here.
    /// - Then the messages waiting to render again render in the rows shown.
    /// - Once nothing waits to show, the current search stop takes its next
    ///   step ([`Self::continue_stop_reveal`]).
    /// - Then the first call of the message of the entry in
    ///   `focus_first_call_of` is focused.
    /// - Then, after a render's rows showed, the deferred copy runs.
    pub(crate) fn receive_view_render(&mut self, viewport_height: usize, wait: Duration) {
        self.receive_render(viewport_height, wait);
        self.render_messages_again(viewport_height);
        if self.is_view_render_pending() {
            return;
        }
        self.continue_stop_reveal(viewport_height);
        if self.is_view_render_pending() {
            return;
        }
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        let focus_first_call_of = state.focus_first_call_of.take();
        let runs_deferred_copy = std::mem::take(&mut state.runs_deferred_copy_once_shown);
        if let Some(entry) = focus_first_call_of {
            self.focus_first_call_of(entry, viewport_height);
        }
        if runs_deferred_copy {
            self.run_deferred_copy();
        }
    }

    fn receive_render(&mut self, viewport_height: usize, wait: Duration) {
        let Some(rendered) = self
            .viewer_render
            .as_mut()
            .and_then(|worker| worker.take_rendered(wait))
        else {
            return;
        };
        let generation = rendered.generation;
        let awaits = |state: &ViewState| {
            state
                .pending_render
                .is_some_and(|pending| pending.generation == generation)
        };
        if matches!(&self.app_mode, AppMode::View(state) if awaits(state)) {
            self.show_awaited_render(viewport_height, rendered);
        } else if self.opening_view().is_some_and(awaits) {
            self.finish_open(viewport_height, rendered);
        } else {
            self.release_rows(Arc::new(rendered.rendered_conversation.lines));
        }
    }

    /// Show `rendered`, the render the viewer awaits, and release the rows it
    /// replaces: a tail in place of the shown rows from its start's row on.
    /// Once a reload's rows show, the reload queued behind it starts.
    pub(super) fn show_awaited_render(&mut self, viewport_height: usize, rendered: Rendered) {
        let arrived = match rendered.rows_to_render {
            RowsToRender::Whole => ArrivedRows::Whole(rendered.rendered_conversation),
            RowsToRender::Tail(start) => ArrivedRows::Tail {
                row: start.row,
                tail: rendered.rendered_conversation,
            },
        };
        self.show_awaited(viewport_height, arrived, rendered.options);
    }

    /// Show `arrived`, the rows the viewer awaits, rendered with `options`,
    /// and release the rows they replace. Once a reload's rows show, the
    /// reload queued behind it starts.
    fn show_awaited(
        &mut self,
        viewport_height: usize,
        arrived: ArrivedRows,
        options: RenderOptions,
    ) {
        if let AppMode::View(state) = &mut self.app_mode {
            state.pending_render = None;
            state.runs_deferred_copy_once_shown = true;
        }
        let replaced = self.show_render(viewport_height, arrived, options);
        self.release_rows(replaced);
        self.start_or_show_queued_reload();
    }

    /// Free `rows`, no longer shown, on the `viewer-render` thread.
    fn release_rows(&self, rows: Arc<Vec<RenderedLine>>) {
        if let Some(worker) = &self.viewer_render {
            worker.release(rows);
        }
    }

    /// Focus the first call of the focused message when that message is
    /// `entry`'s.
    fn focus_first_call_of(&mut self, entry: usize, viewport_height: usize) {
        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        let is_focused = Self::focused_message_range(state)
            .is_some_and(|(_, message)| message.entry_index == entry);
        if is_focused {
            self.focus_first_call(viewport_height);
        }
    }

    /// The options `state`'s conversation renders with: the view's modes,
    /// width and expanded outputs, today's date and the clock's zone.
    pub(super) fn view_render_options(&self, state: &ViewState) -> RenderOptions {
        state.render_options(self.today(), self.clock().zone())
    }

    /// The options a session opened in a frame `frame_width` columns wide
    /// renders with, before anything in it is expanded or revealed.
    pub(super) fn opening_render_options(&self, frame_width: usize) -> RenderOptions {
        RenderOptions {
            tool_display: self.tool_display,
            show_thinking: self.show_thinking,
            show_timing: self.show_timing,
            content_width: crate::tui::viewer::content_width(frame_width, self.show_timing),
            revealed_blocks: BTreeSet::new(),
            expanded_tool_outputs: BTreeSet::new(),
            can_expand: true,
            today: self.today(),
            zone: self.clock().zone(),
        }
    }

    /// Show `arrived`, rows of the open conversation rendered with
    /// `options`, keeping the anchor message on its row and the focused call
    /// focused.
    ///
    /// Rows of an earlier read (`RowsRead::Earlier`) are a reload's: the
    /// anchor and the focused call move into the newer read through the
    /// relocation; a reader at the bottom stays at the bottom so new
    /// messages show; and messages the newer read adds or drops set the
    /// view's `CountHighlight`.
    ///
    /// Returns the rows no longer shown: the replaced ones, or `arrived`'s
    /// without a viewer.
    fn show_render(
        &mut self,
        viewport_height: usize,
        arrived: ArrivedRows,
        options: RenderOptions,
    ) -> Arc<Vec<RenderedLine>> {
        let now = self.clock().now();
        let AppMode::View(state) = &mut self.app_mode else {
            return Arc::new(arrived.into_lines());
        };
        let rows_read = std::mem::replace(&mut state.rows_read, RowsRead::Current);
        let relocation = match &rows_read {
            RowsRead::Earlier(relocation) => Some(relocation),
            RowsRead::Current | RowsRead::BeforeFirstRead => None,
        };
        let is_reload = relocation.is_some();
        let stick_to_bottom = is_reload && state.is_at_bottom(viewport_height);
        let gone_messages = relocation.map_or(0, |relocation| {
            state
                .message_ranges
                .iter()
                .filter(|message| relocation.get(message.entry_index).is_none())
                .count()
        });
        let place = ViewPlace::of(state, relocation);

        let (released, _) = state.put_arrived_rows(arrived);
        state.total_lines = state.rendered_lines.len();
        state.index_calls();
        state.current_stop_rows = None;
        state.rows_options = Some(options);
        if !matches!(rows_read, RowsRead::Current) {
            state.is_copy_missing = false;
            state.reload_rows_shown_at = Some(now);
        }
        if is_reload {
            state.hovered_tool_output = None;
        }

        place.restore(state, viewport_height);
        let max_scroll = state.total_lines.saturating_sub(viewport_height);
        if stick_to_bottom {
            state.scroll_offset = max_scroll;
            if state.message_nav_active {
                Self::sync_focus_to_scroll(state, viewport_height);
            }
        }

        // Messages are counted by entry, not by range: a display key pressed
        // during the reload's render changes how many ranges the same
        // messages make.
        if let Some(relocation) = relocation {
            let earlier_entries = relocation.later_indices_of_earlier_entries();
            let new_messages = state
                .message_ranges
                .iter()
                .filter(|message| !earlier_entries.contains(&message.entry_index))
                .count();
            if new_messages + gone_messages > 0 {
                state.count_highlight = Some(CountHighlight {
                    until: now + COUNT_HIGHLIGHT,
                    arrived_below: (stick_to_bottom && new_messages > 0).then_some(new_messages),
                });
            }
        }

        released
    }

    /// Mark the search texts of the entries from `first_changed` on as
    /// replaced by a reload whose entries `relocation` moves. An open search
    /// runs again over the new texts and keeps its position, moved with its
    /// entries ([`ViewStops::kept_position`]).
    fn search_reloaded_texts(&mut self, first_changed: usize, relocation: &EntryRelocation) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        state.stop_texts_changed_from = Some(
            state
                .stop_texts_changed_from
                .map_or(first_changed, |changed| changed.min(first_changed)),
        );
        if state.search_mode == ViewSearchMode::Off || state.search_query.is_empty() {
            return;
        }
        let kept = state.search_stops.kept_position(relocation);
        match state.pending_search {
            Some(PendingViewSearch::Paused { .. }) => {}
            Some(PendingViewSearch::Running {
                arrival: StopsArrival::AtFirstStop { .. },
                ..
            }) => self.send_query_search(),
            _ => self.send_view_search(StopsArrival::KeepsPosition { kept }),
        }
    }

    /// `]` and `[` walk one list of stops: a message with no expanded run, or
    /// each call of one that has. Every `]` is undone by one `[`, so
    /// overshooting a run's end costs nothing.
    ///
    /// The run as a whole is not a stop. `←` focuses it, and `]` from there
    /// leaves the run rather than stepping back into its calls.
    ///
    /// Inside a message whose blocks `→` focused, the blocks and a focused
    /// list's items are stops too, until the focus leaves the message.
    /// Inside a call whose invocation `→` focused, its invocation and result
    /// are, until the focus leaves the call.
    fn step_focus(&mut self, viewport_height: usize, step: fn(&ViewState, Focus) -> Option<Focus>) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        if state.message_ranges.is_empty() {
            return;
        }
        if !state.message_nav_active {
            state.message_nav_active = true;
            Self::sync_focus_to_scroll(state, viewport_height);
        }
        let Some(stop) = state.focus.and_then(|focus| step(state, focus)) else {
            return;
        };
        state.focus = Some(stop);
        Self::ensure_focus_visible(state, viewport_height);
    }

    fn next_stop(state: &ViewState, focus: Focus) -> Option<Focus> {
        if let Some(text_block) = focus.text_block {
            if let Some(next) = state.text_stop_after(focus.message_index, text_block) {
                return Some(Focus {
                    text_block: Some(next),
                    ..focus
                });
            }
            return Self::next_stop(state, Focus::message(focus.message_index));
        }
        if focus.call_part.is_some() {
            return match state.call_part_after(focus) {
                Some(part) => Some(Focus {
                    call_part: Some(part),
                    ..focus
                }),
                None => Self::next_stop(state, focus.whole_call()),
            };
        }
        if let Some(call) = focus.call_index {
            let calls = Self::message_calls(state, focus.message_index);
            if calls.contains(&(call + 1)) {
                return Some(Focus {
                    call_index: Some(call + 1),
                    ..focus
                });
            }
        }
        let next_message = focus.message_index + 1;
        (next_message < state.message_ranges.len())
            .then(|| Self::first_stop_in(state, next_message))
    }

    fn prev_stop(state: &ViewState, focus: Focus) -> Option<Focus> {
        if let Some(text_block) = focus.text_block {
            if let Some(previous) = state.text_stop_before(focus.message_index, text_block) {
                return Some(Focus {
                    text_block: Some(previous),
                    ..focus
                });
            }
            return Self::prev_stop(state, Focus::message(focus.message_index));
        }
        if focus.call_part.is_some() {
            return match state.call_part_before(focus) {
                Some(part) => Some(Focus {
                    call_part: Some(part),
                    ..focus
                }),
                None => Self::prev_stop(state, focus.whole_call()),
            };
        }
        if let Some(call) = focus.call_index {
            let calls = Self::message_calls(state, focus.message_index);
            if let Some(prev) = call.checked_sub(1).filter(|prev| calls.contains(prev)) {
                return Some(Focus {
                    call_index: Some(prev),
                    ..focus
                });
            }
        }
        let prev_message = focus.message_index.checked_sub(1)?;
        Some(Self::last_stop_in(state, prev_message))
    }

    /// Where a step down into `message_index` lands: the first call of an
    /// expanded run, or the message itself when it has no calls.
    fn first_stop_in(state: &ViewState, message_index: usize) -> Focus {
        Focus {
            call_index: Self::message_calls(state, message_index).next(),
            ..Focus::message(message_index)
        }
    }

    /// The same from below, so one `[` undoes the `]` that left the run.
    fn last_stop_in(state: &ViewState, message_index: usize) -> Focus {
        Focus {
            call_index: Self::message_calls(state, message_index).last(),
            ..Focus::message(message_index)
        }
    }

    fn ensure_focus_visible(state: &mut ViewState, viewport_height: usize) {
        let Some(focus) = state.focus else {
            return;
        };
        let row = match (focus.call_index, state.focused_text()) {
            (Some(call), _) => match state.focused_call_part() {
                Some((_, part)) => Some(part.start_line),
                None => state.call_ranges.get(call).map(|c| c.input.start_line),
            },
            (None, Some(text)) => Some(text.rows.start),
            (None, None) => {
                Self::focused_message_range(state).map(|(_, message)| message.start_line)
            }
        };
        if let Some(row) = row {
            Self::ensure_line_visible(state, row, viewport_height);
        }
    }

    /// Focus `text_block` of the focused message and scroll its first row
    /// into view, as [`Self::focus_call`] does a call's.
    fn focus_text_block(state: &mut ViewState, text_block: TextBlockFocus, viewport_height: usize) {
        let Some(focus) = &mut state.focus else {
            return;
        };
        focus.text_block = Some(text_block);
        if let Some(text) = state.focused_text() {
            Self::ensure_line_visible(state, text.rows.start, viewport_height);
        }
    }

    pub(super) fn focus_next(&mut self, viewport_height: usize) {
        self.step_focus(viewport_height, Self::next_stop);
    }

    pub(super) fn focus_prev(&mut self, viewport_height: usize) {
        self.step_focus(viewport_height, Self::prev_stop);
    }

    fn focused_call_is_active(&self) -> bool {
        matches!(&self.app_mode, AppMode::View(state) if state.focused_call().is_some())
    }

    fn focus_first_call(&mut self, viewport_height: usize) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        let calls = Self::focused_message_calls(state);
        if !calls.is_empty() {
            Self::focus_call(state, calls.start, viewport_height);
        }
    }

    fn focus_call(state: &mut ViewState, call: usize, viewport_height: usize) {
        let Some(focus) = &mut state.focus else {
            return;
        };
        focus.call_index = Some(call);
        focus.call_part = None;
        let first_row = state.call_ranges[call].input.start_line;
        Self::ensure_line_visible(state, first_row, viewport_height);
    }

    /// Focus the focused call's invocation and scroll its first row into
    /// view, as [`Self::focus_call`] does the call's.
    fn focus_invocation(state: &mut ViewState, viewport_height: usize) {
        let Some(focus) = state
            .focus
            .as_mut()
            .filter(|focus| focus.call_index.is_some())
        else {
            return;
        };
        focus.call_part = Some(CallPart::Invocation);
        if let Some(first_row) = state
            .focused_call_part()
            .map(|(_, invocation)| invocation.start_line)
        {
            Self::ensure_line_visible(state, first_row, viewport_height);
        }
    }

    fn focused_message_calls(state: &ViewState) -> std::ops::Range<usize> {
        match state.focused_message() {
            Some(message) => Self::message_calls(state, message),
            None => 0..0,
        }
    }

    /// The calls of `message`, as a range of indices into `call_ranges`. Empty
    /// unless the message is a tool run someone expanded.
    fn message_calls(state: &ViewState, message: usize) -> std::ops::Range<usize> {
        let Some(message) = state.message_ranges.get(message) else {
            return 0..0;
        };
        let message_rows = message.start_line..message.end_line;
        let first = state
            .call_ranges
            .partition_point(|call| call.input.start_line < message_rows.start);
        let count = state.call_ranges[first..]
            .iter()
            .take_while(|call| message_rows.contains(&call.input.start_line))
            .count();
        first..first + count
    }

    pub(super) fn focused_call_range(state: &ViewState) -> Option<&CallRange> {
        state
            .focused_call()
            .and_then(|call| state.call_ranges.get(call))
    }

    /// At a message stop, `→` first expands what it expands today: a tool
    /// run, a truncated task report, reply or tool output. Once nothing is
    /// left to expand and no call to focus, it focuses the message's first
    /// block ([`ViewState::first_text_stop`]). On a list it focuses the
    /// first item. On a call, see [`Self::expand_focused_call`].
    pub(super) fn expand_focused(&mut self, viewport_height: usize) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        if let Some(focus) = state.focus
            && let Some(text_block) = focus.text_block
        {
            if let Some(item) = state.first_item_stop(focus.message_index, text_block) {
                Self::focus_text_block(state, item, viewport_height);
            }
            return;
        }
        if state.focused_call().is_some() {
            return self.expand_focused_call(viewport_height);
        }
        let ids = Self::focused_tool_output_ids(state);
        if ids.is_empty() {
            return Self::focus_first_text_block(state, viewport_height);
        }
        let message_stop_entry =
            Self::focused_message_range(state).map(|(_, message)| message.entry_index);
        if !Self::expand_all(state, ids.clone()) {
            if message_stop_entry.is_some() {
                self.focus_first_call(viewport_height);
                if let AppMode::View(state) = &mut self.app_mode {
                    Self::focus_first_text_block(state, viewport_height);
                }
            }
            return;
        }
        self.schedule_toggled_outputs_render(&ids);
        let Some(entry) = message_stop_entry else {
            return;
        };
        if !self.is_view_render_pending() {
            return self.focus_first_call(viewport_height);
        }
        if let AppMode::View(state) = &mut self.app_mode {
            // The run's calls show in the new rows; the first is focused
            // once they show.
            state.focus_first_call_of = state.entry_in_newest_read(entry);
        }
    }

    /// `→` on a call expands its truncated body and output. Once nothing is
    /// left to expand, it focuses the call's invocation. On a part of the
    /// call it does nothing.
    fn expand_focused_call(&mut self, viewport_height: usize) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        if state.focused_call_part().is_some() {
            return;
        }
        let ids = Self::focused_tool_output_ids(state);
        if Self::expand_all(state, ids.clone()) {
            self.schedule_toggled_outputs_render(&ids);
        } else {
            Self::focus_invocation(state, viewport_height);
        }
    }

    /// Focus the first block of the focused message, at its message stop in
    /// message navigation, as [`ViewState::first_text_stop`] finds it.
    fn focus_first_text_block(state: &mut ViewState, viewport_height: usize) {
        let Some(focus) = state.focus else {
            return;
        };
        if !state.message_nav_active || focus.call_index.is_some() {
            return;
        }
        if let Some(first) = state.first_text_stop(focus.message_index) {
            Self::focus_text_block(state, first, viewport_height);
        }
    }

    /// `←` moves the focus from an item to its list, or to its message when
    /// the list is the message's only block; from a block to its message;
    /// and from a part of a call to the call. Elsewhere it collapses what the
    /// focused stop expanded; with nothing expanded, it moves the focus from
    /// a call to its message, or hides the blocks a search revealed in the
    /// message.
    pub(super) fn collapse_focused(&mut self) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        if let Some(focus) = state.focus
            && let Some(text_block) = focus.text_block
        {
            state.focus = Some(Focus {
                text_block: state.text_stop_outward(focus.message_index, text_block),
                ..focus
            });
            return;
        }
        if state.focused_call_part().is_some() {
            state.focus = state.focus.map(Focus::whole_call);
            return;
        }
        let ids = Self::focused_tool_output_ids(state);
        if Self::collapse_all(state, ids.clone()) {
            self.schedule_toggled_outputs_render(&ids);
            return;
        }
        if let Some(focus) = &mut state.focus
            && focus.call_index.is_some()
        {
            *focus = Focus::message(focus.message_index);
            return;
        }
        if Self::hide_focused_revealed_blocks(state) {
            self.request_view_render();
        }
    }

    /// Hide the thinking blocks, sub-agent message or recap a search
    /// revealed in the focused message. True when it hid any.
    fn hide_focused_revealed_blocks(state: &mut ViewState) -> bool {
        let Some(entry_index) =
            Self::focused_message_range(state).map(|(_, message)| message.entry_index)
        else {
            return false;
        };
        let before = state.revealed_blocks.len();
        state
            .revealed_blocks
            .retain(|place| place.entry_index != entry_index);
        state.revealed_blocks.len() != before
    }

    pub(super) fn toggle_focused(&mut self) {
        let AppMode::View(state) = &mut self.app_mode else {
            return;
        };
        let ids = Self::focused_tool_output_ids(state);
        if ids.is_empty() {
            return;
        }
        let is_every_id_expanded = ids
            .iter()
            .all(|id| state.expanded_tool_outputs.contains(id));
        if is_every_id_expanded {
            Self::collapse_all(state, ids.clone());
        } else {
            Self::expand_all(state, ids.clone());
        }
        self.schedule_toggled_outputs_render(&ids);
    }

    /// True when at least one id was collapsed before.
    fn expand_all(state: &mut ViewState, ids: BTreeSet<ToolOutputId>) -> bool {
        let mut was_collapsed = false;
        for id in ids {
            was_collapsed |= state.expanded_tool_outputs.insert(id);
        }
        was_collapsed
    }

    /// True when at least one id was expanded before.
    fn collapse_all(state: &mut ViewState, ids: BTreeSet<ToolOutputId>) -> bool {
        let mut was_expanded = false;
        for id in ids {
            was_expanded |= state.expanded_tool_outputs.remove(&id);
        }
        was_expanded
    }

    /// The ids the focused stop toggles: a focused call's expandable areas,
    /// a focused block's clickable rows (a truncated reply's), otherwise the
    /// focused message's own rows, in `parsed_conversation`.
    fn focused_tool_output_ids(state: &ViewState) -> BTreeSet<ToolOutputId> {
        let shown_ids = match (Self::focused_call_range(state), state.focused_text()) {
            (Some(call), _) => call
                .areas()
                .filter(|area| Self::is_expandable(state, area))
                .map(|area| area.id.clone())
                .collect(),
            (None, Some(text)) => state.rendered_lines[text.rows]
                .iter()
                .filter(|line| line.clickable)
                .filter_map(|line| line.tool_output_id.clone())
                .collect(),
            (None, None) => Self::focused_message_tool_output_ids(state),
        };
        shown_ids
            .into_iter()
            .filter_map(|id| state.id_in_newest_read(id))
            .collect()
    }

    /// The renderer marks a row clickable only where a click toggles it: a
    /// truncated body, its `(N more lines...)` row, or an expanded body.
    fn is_expandable(state: &ViewState, area: &CallArea) -> bool {
        state.rendered_lines[area.start_line..area.end_line]
            .iter()
            .any(|line| line.clickable)
    }

    pub(super) fn sync_focus_after_scroll(&mut self, viewport_height: usize) {
        if let AppMode::View(ref mut state) = self.app_mode
            && state.message_nav_active
        {
            Self::sync_focus_to_scroll(state, viewport_height);
        }
    }

    pub fn scroll_view(&mut self, delta: isize, viewport_height: usize) {
        if let AppMode::View(ref mut state) = self.app_mode {
            if state.search_mode == ViewSearchMode::Typing {
                return;
            }
            let max_scroll = state.total_lines.saturating_sub(viewport_height);
            let new_offset = if delta >= 0 {
                state
                    .scroll_offset
                    .saturating_add(delta as usize)
                    .min(max_scroll)
            } else {
                state.scroll_offset.saturating_sub((-delta) as usize)
            };
            state.scroll_offset = new_offset;
            self.sync_focus_after_scroll(viewport_height);
        }
    }

    pub fn scroll_mouse(&mut self, delta: isize, viewport_height: usize) {
        if self.dialog_mode != DialogMode::None {
            return;
        }

        match self.app_mode {
            AppMode::List => {
                self.clear_selection_anchor_on_loaded_list();
                self.move_selection_by(delta.signum());
            }
            AppMode::View(_) => self.scroll_view(delta, viewport_height),
        }
    }

    fn view_line_at_row(&self, row: u16, frame_area: Rect) -> Option<usize> {
        let AppMode::View(state) = &self.app_mode else {
            return None;
        };
        if self.dialog_mode != DialogMode::None {
            return None;
        }
        let layout = ui::view_layout_rects(frame_area, self, state);
        if row < layout.content.y || row >= layout.content.y.saturating_add(layout.content.height) {
            return None;
        }
        Some(state.scroll_offset + (row - layout.content.y) as usize)
    }

    fn message_idx_at_line(ranges: &[MessageRange], line_idx: usize) -> Option<usize> {
        let idx = ranges.partition_point(|m| m.end_line <= line_idx);
        ranges
            .get(idx)
            .is_some_and(|m| line_idx >= m.start_line && line_idx < m.end_line)
            .then_some(idx)
    }

    fn view_tool_output_at_line(&self, line_idx: usize) -> Option<ToolOutputId> {
        let AppMode::View(state) = &self.app_mode else {
            return None;
        };
        state.rendered_lines.get(line_idx).and_then(|line| {
            if line.clickable {
                line.tool_output_id.clone()
            } else {
                None
            }
        })
    }

    pub fn handle_view_mouse_move(&mut self, row: u16, frame_area: Rect) -> bool {
        let next = self
            .view_line_at_row(row, frame_area)
            .and_then(|line_idx| self.view_tool_output_at_line(line_idx));
        let AppMode::View(state) = &mut self.app_mode else {
            return false;
        };
        if state.hovered_tool_output == next {
            return false;
        }
        state.hovered_tool_output = next;
        true
    }

    pub fn handle_view_click(&mut self, row: u16, frame_area: Rect) -> bool {
        let Some(line_idx) = self.view_line_at_row(row, frame_area) else {
            return false;
        };
        let tool_output = self.view_tool_output_at_line(line_idx);
        let message_idx = if let AppMode::View(state) = &self.app_mode {
            Self::message_idx_at_line(&state.message_ranges, line_idx)
        } else {
            None
        };
        if tool_output.is_none() && message_idx.is_none() {
            return false;
        }

        let AppMode::View(state) = &mut self.app_mode else {
            return false;
        };
        let mut changed = false;
        if let Some(focus) = &mut state.focus
            && (focus.call_index.is_some() || focus.text_block.is_some())
        {
            *focus = Focus::message(focus.message_index);
            changed = true;
        }
        if let Some(message_index) = message_idx
            && (!state.message_nav_active || state.focused_message() != Some(message_index))
        {
            state.message_nav_active = true;
            state.focus = Some(Focus::message(message_index));
            changed = true;
        }
        let mut toggled_output = None;
        if let Some(id) = tool_output {
            if let Some(id_in_newest_read) = state.id_in_newest_read(id.clone()) {
                Self::toggle_expanded_tool_output(state, id_in_newest_read.clone());
                toggled_output = Some(id_in_newest_read);
            }
            state.hovered_tool_output = Some(id);
            changed = true;
        }
        // The rows don't depend on the focus: only a tool output expanded or
        // collapsed renders them again.
        if let Some(id) = toggled_output {
            self.schedule_toggled_outputs_render(&BTreeSet::from([id]));
        }
        changed
    }

    /// Rows inside the message's calls are excluded: in `tools·sum` they
    /// belong to the call stops, so an expanded run yields its run row alone.
    fn focused_message_tool_output_ids(state: &ViewState) -> BTreeSet<ToolOutputId> {
        if !state.message_nav_active {
            return BTreeSet::new();
        }
        let Some((message_index, message)) = Self::focused_message_range(state) else {
            return BTreeSet::new();
        };
        let calls = &state.call_ranges[Self::message_calls(state, message_index)];
        let is_inside_a_call = |row: usize| calls.iter().any(|call| call.contains_line(row));
        message
            .rows()
            .filter(|&row| !is_inside_a_call(row))
            .filter_map(|row| state.rendered_lines.get(row))
            .filter(|line| line.clickable)
            .filter_map(|line| line.tool_output_id.clone())
            .collect()
    }

    fn focused_message_range(state: &ViewState) -> Option<(usize, &MessageRange)> {
        let message_index = state.focused_message()?;
        let message = state.message_ranges.get(message_index)?;
        Some((message_index, message))
    }

    fn toggle_expanded_tool_output(state: &mut ViewState, id: ToolOutputId) {
        if !state.expanded_tool_outputs.remove(&id) {
            state.expanded_tool_outputs.insert(id);
        }
    }

    /// Keep the focus where the scroll left it on screen. A focus that drifted
    /// off an edge moves to the on-screen stop nearest that edge: the first
    /// when it drifted off the top, the last when it drifted off the bottom.
    ///
    /// Never scrolls. The scroll keys call this after moving the offset.
    fn sync_focus_to_scroll(state: &mut ViewState, viewport_height: usize) {
        if state.message_ranges.is_empty() {
            return;
        }
        let viewport = state.scroll_offset..state.scroll_offset + viewport_height;
        let drift = Self::focused_message_drift(state, &viewport);
        let Some(message_index) = Self::clamped_message(state, &viewport, drift) else {
            return;
        };
        let call_index = Self::clamped_call(state, &viewport, message_index, drift);
        let call_part = call_index.and_then(|call| Self::clamped_call_part(state, &viewport, call));
        let text_block = Self::clamped_text_block(state, &viewport, message_index);
        state.focus = Some(Focus {
            message_index,
            call_index,
            call_part,
            text_block,
        });
    }

    /// The focused part of `call` while its rows are on screen; `None` when
    /// the focus moved to another call, or the part drifted off screen.
    fn clamped_call_part(
        state: &ViewState,
        viewport: &std::ops::Range<usize>,
        call: usize,
    ) -> Option<CallPart> {
        let (part, area) = state
            .focused_call_part()
            .filter(|_| state.focused_call() == Some(call))?;
        FocusDrift::of(area.rows(), viewport)
            .is_on_screen()
            .then_some(part)
    }

    /// The block or item inside `message_index` the focus lands on: the
    /// focused one while it is on screen. A focused item or block that
    /// drifted off an edge moves to the on-screen item of its list nearest
    /// that edge, otherwise to the nearest on-screen block. `None` when the
    /// focus moved to another message, or when no block of the message is on
    /// screen.
    fn clamped_text_block(
        state: &ViewState,
        viewport: &std::ops::Range<usize>,
        message_index: usize,
    ) -> Option<TextBlockFocus> {
        let mut focused = state
            .focus
            .filter(|focus| focus.message_index == message_index)?
            .text_block?;
        let blocks = state.text_blocks_of(message_index);
        let block = blocks.get(focused.block)?;
        let is_on_screen =
            |rows: &std::ops::Range<usize>| FocusDrift::of(rows.clone(), viewport).is_on_screen();
        if let Some(item) = focused.item {
            let items = block.items(&state.rendered_lines);
            let landed = items
                .iter()
                .find(|shown| shown.item == item)
                .map(|shown| FocusDrift::of(shown.rows.clone(), viewport))
                .and_then(|drift| {
                    let on_screen = items
                        .iter()
                        .filter(|shown| is_on_screen(&shown.rows))
                        .map(|shown| shown.item);
                    drift.clamp(Some(item), on_screen)
                });
            if landed.is_some() {
                return Some(TextBlockFocus {
                    item: landed,
                    ..focused
                });
            }
            focused = list_of_item(&blocks, focused)?;
        }
        let on_screen = blocks
            .iter()
            .enumerate()
            .filter(|(_, shown)| is_on_screen(&shown.rows))
            .map(|(index, _)| index);
        FocusDrift::of(block.rows.clone(), viewport)
            .clamp(Some(focused.block), on_screen)
            .map(|block| TextBlockFocus { block, item: None })
    }

    /// A view with no message focused yet reads as drifted off the top, so the
    /// focus lands on the first message on screen.
    fn focused_message_drift(state: &ViewState, viewport: &std::ops::Range<usize>) -> FocusDrift {
        match state
            .focused_message()
            .and_then(|index| state.message_ranges.get(index))
        {
            Some(message) => FocusDrift::of(message.rows(), viewport),
            None => FocusDrift::OffTop,
        }
    }

    /// `None` when the focus drifted off an edge and no message is on screen,
    /// which leaves the focus where it was.
    fn clamped_message(
        state: &ViewState,
        viewport: &std::ops::Range<usize>,
        drift: FocusDrift,
    ) -> Option<usize> {
        let on_screen = state
            .message_ranges
            .iter()
            .enumerate()
            .filter(|(_, message)| FocusDrift::of(message.rows(), viewport).is_on_screen())
            .map(|(index, _)| index);
        drift.clamp(state.focused_message(), on_screen)
    }

    /// The call inside `message_index` the focus lands on. `None` when the
    /// message has no calls, or none on screen. That is the clearing the other
    /// focus moves do when they leave a message.
    fn clamped_call(
        state: &ViewState,
        viewport: &std::ops::Range<usize>,
        message_index: usize,
        message_drift: FocusDrift,
    ) -> Option<usize> {
        let calls = Self::message_calls(state, message_index);
        let focused = state.focused_call().filter(|call| calls.contains(call));
        // A call still in the focused message drifts on its own rows. One left
        // behind in another message inherits the message's drift, so both
        // levels land on the same edge.
        let drift = match focused {
            Some(call) => Self::call_drift(&state.call_ranges[call], viewport),
            None => message_drift,
        };
        let on_screen = calls.filter(|&call| state.call_ranges[call].overlaps(viewport));
        drift.clamp(focused, on_screen)
    }

    /// A call's input and result are separate areas, with other calls' rows
    /// possibly between them. A viewport that fell into that gap counts as off
    /// the top, since the input row is the one the focus marks.
    fn call_drift(call: &CallRange, viewport: &std::ops::Range<usize>) -> FocusDrift {
        if call.overlaps(viewport) {
            FocusDrift::OnScreen
        } else if call.input.start_line >= viewport.end {
            FocusDrift::OffBottom
        } else {
            FocusDrift::OffTop
        }
    }

    fn ensure_line_visible(state: &mut ViewState, line_idx: usize, viewport_height: usize) {
        let max_scroll = state.total_lines.saturating_sub(viewport_height);
        if line_idx < state.scroll_offset || line_idx >= state.scroll_offset + viewport_height {
            state.scroll_offset = line_idx.min(max_scroll);
        }
    }

    fn copy_focused_message(&mut self, viewport_height: usize) {
        if let AppMode::View(ref mut state) = self.app_mode
            && !state.message_nav_active
        {
            state.message_nav_active = true;
            Self::sync_focus_to_scroll(state, viewport_height);
        }

        let AppMode::View(state) = &self.app_mode else {
            return;
        };
        let Some(entry_index) = state
            .focused_message()
            .and_then(|index| state.message_ranges.get(index))
            .map(|message| message.entry_index)
        else {
            return;
        };
        let options = crate::tui::export::ExportOptions {
            show_tools: state.tool_display.is_visible(),
            show_thinking: state.show_thinking,
        };
        // The entry as the viewer read it: the file may have grown since.
        let text = state
            .parsed_conversation
            .entry(entry_index)
            .map(|entry| crate::tui::export::format_entry_for_clipboard(entry, options));

        match text {
            Some(text) if text.is_empty() => {
                self.set_status(NO_TEXT_TO_COPY.to_owned());
            }
            Some(text) => self.copy_to_clipboard("Message", &text),
            None => self.set_status("Message not found".to_owned()),
        }
    }

    /// Copy the focused call, part of a call, block or message; while the
    /// open session's refresh is pending, once it finishes, so the copy holds
    /// the newest messages.
    pub(super) fn copy_focused(&mut self, viewport_height: usize) {
        if self.defers_copy() {
            self.deferred_copy = Some(DeferredCopy::Focused { viewport_height });
            return;
        }
        self.copy_focused_now(viewport_height);
    }

    fn copy_focused_now(&mut self, viewport_height: usize) {
        if self.focused_call_is_active() {
            self.copy_focused_call();
        } else if !self.copy_focused_text() {
            self.copy_focused_message(viewport_height);
        }
    }

    /// Render the viewer's rows again, or the pending open's, for a frame
    /// `frame_width` columns wide when they were requested for another width.
    pub fn check_view_resize(&mut self, frame_width: usize) {
        let (now, today, zone) = (self.clock().now(), self.today(), self.clock().zone());
        let state = match &mut self.app_mode {
            AppMode::View(state) => Some(state),
            AppMode::List => self
                .pending_open
                .as_mut()
                .and_then(super::PendingOpen::opening_view_mut),
        };
        let Some(state) = state.filter(|state| state.frame_width != frame_width) else {
            return;
        };
        state.frame_width = frame_width;
        let options = state.render_options(today, zone);
        request_render(
            &mut self.viewer_render,
            state,
            options,
            RowsToRender::Whole,
            now,
        );
    }
}

/// The rows the focus marks, relative to the viewport after a scroll: still
/// on screen, or off an edge.
#[derive(Clone, Copy, Debug)]
enum FocusDrift {
    OnScreen,
    OffTop,
    OffBottom,
}

impl FocusDrift {
    fn of(rows: std::ops::Range<usize>, viewport: &std::ops::Range<usize>) -> Self {
        if rows.end <= viewport.start {
            Self::OffTop
        } else if rows.start >= viewport.end {
            Self::OffBottom
        } else {
            Self::OnScreen
        }
    }

    fn is_on_screen(self) -> bool {
        matches!(self, Self::OnScreen)
    }

    fn clamp(
        self,
        current: Option<usize>,
        mut on_screen: impl DoubleEndedIterator<Item = usize>,
    ) -> Option<usize> {
        match self {
            Self::OnScreen => current,
            Self::OffTop => on_screen.next(),
            Self::OffBottom => on_screen.next_back(),
        }
    }
}

/// Ask `worker`, the `viewer-render` thread, started by the first request,
/// for a render of the rows `rows_to_render` selects of `state`'s
/// conversation with `options`, made at `now`, superseding the running
/// render.
fn request_render(
    worker: &mut Option<super::viewer_render::ViewerRenderWorker>,
    state: &mut ViewState,
    options: RenderOptions,
    rows_to_render: RowsToRender,
    now: crate::clock::Moment,
) {
    let generation = worker
        .get_or_insert_with(super::viewer_render::ViewerRenderWorker::spawn)
        .render(
            Arc::clone(&state.parsed_conversation),
            options,
            rows_to_render,
        );
    debug_assert!(
        rows_to_render == RowsToRender::Whole
            || (state.entries_to_render_again.is_empty()
                && state.run_outputs_to_render_again.is_empty()),
        "a tail is requested while no message waits to render again"
    );
    // The render has every expanded output in its options.
    state.entries_to_render_again.clear();
    state.run_outputs_to_render_again.clear();
    match &mut state.pending_render {
        Some(pending) => pending.generation = generation,
        None => {
            state.pending_render = Some(PendingRender {
                generation,
                since: now,
            });
        }
    }
}

/// How long the view marks a refresh's change in the message count.
const COUNT_HIGHLIGHT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Clone, Copy, Debug)]
struct ScrollAnchor {
    entry_index: usize,
    relative_row: isize,
}

/// The reader's place in the shown rows: the anchor message and its row on
/// screen, and the focused call, part of a call or block, to find again in
/// new rows.
struct ViewPlace {
    anchor: Option<ScrollAnchor>,
    focused_call_id: Option<ToolOutputId>,
    focused_call_part: Option<CallPart>,
    focused_text: Option<PlacedTextBlock>,
    scroll_offset: usize,
}

/// A focused block, and the texts of its message. The block stays focused
/// in the new rows when the message shows these texts unchanged there.
struct PlacedTextBlock {
    text_block: TextBlockFocus,
    message_texts: Vec<Arc<str>>,
}

impl ViewPlace {
    /// `state`'s place, its entries moved into a newer read through
    /// `relocation` when the new rows are that read's.
    fn of(state: &ViewState, relocation: Option<&EntryRelocation>) -> Self {
        let anchor = capture_anchor(
            &state.message_ranges,
            state.scroll_offset,
            state.focused_message(),
            state.message_nav_active,
        )
        .and_then(|anchor| match relocation {
            Some(relocation) => Some(ScrollAnchor {
                entry_index: relocation.get_or_previous(anchor.entry_index)?,
                ..anchor
            }),
            None => Some(anchor),
        });
        let focused_call_id = App::focused_call_range(state)
            .map(|call| call.input.id.clone())
            .and_then(|id| match relocation {
                Some(relocation) => relocation.tool_output_id(&id),
                None => Some(id),
            });
        let focused_text = state.focus.and_then(|focus| {
            Some(PlacedTextBlock {
                text_block: focus.text_block?,
                message_texts: state.message_texts(focus.message_index),
            })
        });
        Self {
            anchor,
            focused_call_id,
            focused_call_part: state.focused_call_part().map(|(part, _)| part),
            focused_text,
            scroll_offset: state.scroll_offset,
        }
    }

    /// Focus the anchor message and the focused call in `state`'s new rows,
    /// and scroll the anchor message back to its row on screen. The focused
    /// block stays focused, as far as the new rows show it, when the
    /// focused message's text is unchanged; otherwise the message is. The
    /// focused part of the call stays focused while the new rows show it;
    /// otherwise the call is.
    fn restore(self, state: &mut ViewState, viewport_height: usize) {
        let max_scroll = state.total_lines.saturating_sub(viewport_height);

        let resolved_idx = self
            .anchor
            .and_then(|a| find_message_idx_or_prev(&state.message_ranges, a.entry_index))
            .or_else(|| (!state.message_ranges.is_empty()).then_some(0));
        // The call is found again by its id, not its index, so rows opening
        // above it do not move the focus.
        let resolved_call = self.focused_call_id.and_then(|id| {
            state
                .call_ranges
                .iter()
                .position(|call| call.input.id == id)
        });
        let resolved_text = |message_index: usize| {
            let placed = self.focused_text.as_ref()?;
            (state.message_texts(message_index) == placed.message_texts)
                .then(|| state.shown_text_block(message_index, placed.text_block))
                .flatten()
        };
        let resolved_part = resolved_call.and_then(|call| {
            self.focused_call_part
                .filter(|&part| state.call_ranges[call].area(part).is_some())
        });
        let focus = resolved_idx.map(|message_index| Focus {
            message_index,
            call_index: resolved_call,
            call_part: resolved_part,
            text_block: resolved_text(message_index),
        });
        state.focus = focus;

        state.scroll_offset = match (self.anchor, resolved_idx) {
            (Some(a), Some(idx)) => {
                let new_msg = &state.message_ranges[idx];
                let rel = if new_msg.entry_index == a.entry_index {
                    a.relative_row
                } else {
                    a.relative_row.min(0)
                };
                let raw = new_msg.start_line as isize - rel;
                raw.clamp(0, max_scroll as isize) as usize
            }
            _ => self.scroll_offset.min(max_scroll),
        };
    }
}

fn capture_anchor(
    ranges: &[MessageRange],
    scroll_offset: usize,
    focused: Option<usize>,
    nav_active: bool,
) -> Option<ScrollAnchor> {
    if ranges.is_empty() {
        return None;
    }

    let msg = if nav_active {
        focused.and_then(|i| ranges.get(i))
    } else {
        None
    }
    .unwrap_or_else(|| {
        let i = ranges.partition_point(|m| m.start_line < scroll_offset);
        ranges.get(i).unwrap_or_else(|| ranges.last().unwrap())
    });

    Some(ScrollAnchor {
        entry_index: msg.entry_index,
        relative_row: msg.start_line as isize - scroll_offset as isize,
    })
}

/// The rows a stop's text draws in, which [`ViewStop::rank`] counts the
/// stops of: a call's or a result's block, a prompt's or reply's text in its
/// entry, or its entry's thinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct StopRows {
    kind: StopBlockKind,
    entry_index: usize,
    /// The block of a call or a result.
    block_index: Option<usize>,
}

impl StopRows {
    fn of(text: &StopText) -> Self {
        Self {
            kind: text.kind,
            entry_index: text.place.entry_index,
            block_index: matches!(text.kind, StopBlockKind::Call | StopBlockKind::Result)
                .then_some(text.place.block_index),
        }
    }
}

impl ViewStop {
    /// `stop`, on `text`, ranked `rank` among the stops drawn before it in
    /// the same rows.
    fn on(text: &StopText, stop: &Stop, rank: usize) -> Self {
        Self {
            place: text.place,
            kind: text.kind,
            line: stop.line.clone(),
            rank,
        }
    }

    /// `stops[index]`, a stop on `texts`, ranked among the stops before it.
    fn ranked_among(texts: &StopTexts, stops: &[Stop], index: usize) -> Self {
        let texts = texts.texts();
        let rows = |stop: &Stop| StopRows::of(&texts[stop.text]);
        let stop = &stops[index];
        let rank = stops[..index]
            .iter()
            .filter(|earlier| rows(earlier) == rows(stop))
            .count();
        Self::on(&texts[stop.text], stop, rank)
    }
}

impl ViewStops {
    /// The stops `session` found in `texts`, each ranked among the earlier
    /// stops drawn in the same rows: a call's or a result's among its
    /// block's, a prompt's or reply's text among its entry's text, thinking
    /// among its entry's thinking.
    fn of(texts: &StopTexts, session: &SessionStops) -> Self {
        let mut earlier: HashMap<StopRows, usize> = HashMap::new();
        let stops = session
            .stops
            .iter()
            .map(|stop| {
                let text = &texts.texts()[stop.text];
                let rank = earlier.entry(StopRows::of(text)).or_default();
                let view_stop = ViewStop::on(text, stop, *rank);
                *rank += 1;
                view_stop
            })
            .collect();
        let first_index = session.first_by_precedence().unwrap_or(0);
        Self {
            rule: Some(session.rule),
            stops,
            position: StopPosition::On(first_index),
            first_index,
        }
    }

    /// The position among these stops of `kept`, a position among the
    /// stops of an earlier search of the same query; on the first stop by
    /// origin without one.
    fn position_from(&self, kept: Option<&KeptPosition>) -> StopPosition {
        match kept {
            None => StopPosition::On(self.first_index),
            Some(KeptPosition::On(kept)) => StopPosition::On(
                self.stops
                    .iter()
                    .position(|stop| stop.place == kept.place && stop.line == kept.line)
                    .or_else(|| {
                        self.stops
                            .iter()
                            .position(|stop| stop.place.entry_index > kept.place.entry_index)
                    })
                    .unwrap_or(0),
            ),
            Some(KeptPosition::Before {
                previous_stop_entry,
            }) => StopPosition::Before(self.stops.partition_point(|stop| {
                previous_stop_entry.is_some_and(|entry| stop.place.entry_index <= entry)
            })),
        }
    }

    /// The position for a search of a reload's texts to keep, its entries
    /// moved by `relocation`; `None` on a stop without stops, and when the
    /// current stop's entry and every entry before it are gone.
    fn kept_position(&self, relocation: &EntryRelocation) -> Option<KeptPosition> {
        match self.position {
            StopPosition::On(_) => {
                let stop = self.current_stop()?;
                Some(KeptPosition::On(ViewStop {
                    place: StopPlace {
                        entry_index: relocation.get_or_previous(stop.place.entry_index)?,
                        ..stop.place
                    },
                    ..stop.clone()
                }))
            }
            StopPosition::Before(next) => Some(KeptPosition::Before {
                previous_stop_entry: next
                    .checked_sub(1)
                    .and_then(|previous| self.stops.get(previous))
                    .and_then(|stop| relocation.get_or_previous(stop.place.entry_index)),
            }),
        }
    }
}

/// The places `stop`'s blocks are revealed at while thinking is hidden:
/// none for a block that shows; the place of a thinking block, sub-agent
/// message or recap; and with a sub-agent's result, the place of the call
/// it answers, without which summary mode draws neither.
fn blocks_hidden_with_thinking(
    conversation: &ParsedConversation,
    stop: &ViewStop,
) -> Vec<StopPlace> {
    let Some(entry) = conversation.entry(stop.place.entry_index) else {
        return Vec::new();
    };
    let is_hidden = stop.kind == StopBlockKind::Thinking || is_shown_only_with_thinking(entry);
    if !is_hidden {
        return Vec::new();
    }
    let call = (stop.kind == StopBlockKind::Result)
        .then(|| conversation.subagent_call_answered_at(stop.place))
        .flatten();
    std::iter::once(stop.place).chain(call).collect()
}

/// True for an entry that shows whole with thinking alone: a sub-agent
/// message or a recap.
fn is_shown_only_with_thinking(entry: &LogEntry) -> bool {
    match entry {
        LogEntry::PiMetadata { label, .. } => label == RECAP_LABEL,
        entry => is_subagent_entry(entry),
    }
}

/// True for a sub-agent's prompt or reply.
fn is_subagent_entry(entry: &LogEntry) -> bool {
    matches!(
        entry,
        LogEntry::User {
            parent_tool_use_id: Some(_),
            ..
        } | LogEntry::Assistant {
            parent_tool_use_id: Some(_),
            ..
        }
    )
}

/// Reveal the blocks of `stop` that show with thinking alone. True when any
/// wasn't revealed yet.
fn reveal_hidden_with_thinking(state: &mut ViewState, stop: &ViewStop) -> bool {
    blocks_hidden_with_thinking(&state.parsed_conversation, stop)
        .into_iter()
        .fold(false, |revealed_any, place| {
            state.revealed_blocks.insert(place) | revealed_any
        })
}

/// The index of the message that starts at or before the entry at
/// `entry_index`: the entry's own, or the message whose rows contain it.
fn message_containing_entry(state: &ViewState, entry_index: usize) -> Option<usize> {
    state
        .message_ranges
        .partition_point(|message| message.entry_index <= entry_index)
        .checked_sub(1)
}

/// The tool run whose rows contain the entry at `entry_index`, with its
/// id: the message starting at or before the entry, when its first row is a
/// run's.
fn run_message_containing(state: &ViewState, entry_index: usize) -> Option<(usize, ToolOutputId)> {
    let index = message_containing_entry(state, entry_index)?;
    let id = run_id_at(state, state.message_ranges[index].start_line)?;
    Some((index, id))
}

/// The id of the tool run right after the message containing the entry at
/// `entry_index`: the part of a run that the entry, once revealed, split.
fn run_part_after(state: &ViewState, entry_index: usize) -> Option<ToolOutputId> {
    let index = message_containing_entry(state, entry_index)?;
    run_id_at(state, state.message_ranges.get(index + 1)?.start_line)
}

/// The id of the tool run whose rows start at `row`.
fn run_id_at(state: &ViewState, row: usize) -> Option<ToolOutputId> {
    let id = state.rendered_lines.get(row)?.tool_output_id.clone()?;
    id.is_run().then_some(id)
}

/// The id of the truncated output shown in `area`, as its rows show it:
/// collapsed while a click on them expands it.
fn truncated_block_id(state: &ViewState, area: &StopArea) -> Option<ToolOutputId> {
    state
        .rendered_lines
        .get(area.rows.clone())?
        .iter()
        .find_map(|line| {
            let id = line.tool_output_id.as_ref()?;
            (line.clickable && !id.is_run() && !state.expanded_tool_outputs.contains(id))
                .then(|| id.clone())
        })
}

/// The rows a stop's block shows in, with the message containing them and,
/// for a call or result inside an expanded tool run, the call. A metadata
/// row's block is outside every message.
struct StopArea {
    rows: std::ops::Range<usize>,
    message: Option<usize>,
    call: Option<usize>,
}

/// The shown rows of a passage start's block, and of its line.
struct PassageStartRows {
    area: StopArea,
    line: PassageLineRows,
}

/// The rows of a passage start's line among its block's shown rows.
#[derive(Debug, PartialEq, Eq)]
enum PassageLineRows {
    /// The start names its block, not a line.
    WholeBlock,
    Shown(std::ops::Range<usize>),
    /// The block's shown rows don't contain the line.
    Hidden,
}

impl PassageStartRows {
    /// The shown rows of `start`'s block, as a stop's block shows
    /// ([`stop_area`]), and of its line; `None` when the block doesn't show.
    fn of(state: &ViewState, start: PassageStart) -> Option<Self> {
        let block = ViewStop {
            place: start.place,
            kind: start.kind,
            line: 0..0,
            rank: 0,
        };
        let area = stop_area(state, &block)?;
        let line = match start.line {
            None => PassageLineRows::WholeBlock,
            Some(line) => {
                let query = StopQuery::parse(&state.search_query);
                stop_line_rows(
                    &state.rendered_lines,
                    area.rows.clone(),
                    row_content_column(state.show_timing),
                    line.rank,
                    query.finder().stop_line_test(line.rule),
                )
                .map_or(PassageLineRows::Hidden, PassageLineRows::Shown)
            }
        };
        Some(Self { area, line })
    }
}

/// The shown rows of `stop`'s block: a call's or result's own rows; for
/// text, its message's rows before its calls; for thinking, those after
/// them; for a metadata row, the rows between the messages around it. A
/// block inside a collapsed tool run shows in the run's rows.
fn stop_area(state: &ViewState, stop: &ViewStop) -> Option<StopArea> {
    let entry_index = stop.place.entry_index;
    if matches!(stop.kind, StopBlockKind::Call | StopBlockKind::Result)
        && let Some(block) = state.call_index.blocks.get(&BlockLocation {
            entry_index,
            block_index: stop.place.block_index,
        })
    {
        return Some(StopArea {
            message: App::message_idx_at_line(&state.message_ranges, block.rows.start),
            rows: block.rows.clone(),
            call: block.call,
        });
    }
    let entry = state.parsed_conversation.entry(entry_index)?;
    if matches!(entry, LogEntry::PiMetadata { .. }) {
        return Some(StopArea {
            rows: rows_between_messages_around(state, entry_index),
            message: None,
            call: None,
        });
    }
    let message = message_containing_entry(state, entry_index)?;
    let is_own_message = state.message_ranges[message].entry_index == entry_index;
    if !is_own_message && run_message_containing(state, entry_index).is_none() {
        return None;
    }
    let rows = state.message_ranges[message].rows();
    let rows = match (state.call_index.message_calls.get(&message), stop.kind) {
        (_, StopBlockKind::Call | StopBlockKind::Result) | (None, _) => rows,
        (Some(calls), kind) if is_drawn_before_calls(entry, kind) => rows.start..calls.start,
        (Some(calls), _) => calls.end.min(rows.end)..rows.end,
    };
    Some(StopArea {
        rows,
        message: Some(message),
        call: None,
    })
}

/// True when `entry` draws its blocks of `kind` before its calls
/// ([`drawn_block_order`]).
fn is_drawn_before_calls(entry: &LogEntry, kind: StopBlockKind) -> bool {
    let order = drawn_block_order(entry);
    let place_of = |kind| order.iter().position(|drawn| *drawn == kind);
    matches!(
        (place_of(kind), place_of(StopBlockKind::Call)),
        (Some(place), Some(calls)) if place < calls
    )
}

/// The rows between the messages around the entry at `entry_index`, which
/// a metadata row draws in without a message of its own.
fn rows_between_messages_around(state: &ViewState, entry_index: usize) -> std::ops::Range<usize> {
    let next = state
        .message_ranges
        .partition_point(|message| message.entry_index < entry_index);
    let start = next
        .checked_sub(1)
        .map_or(0, |previous| state.message_ranges[previous].end_line);
    let end = state
        .message_ranges
        .get(next)
        .map_or(state.rendered_lines.len(), |message| message.start_line);
    start..end
}

/// The rows of the current stop's line in `area`: the wrapped line after
/// as many earlier lines of the stop rule as the stop's rank among the
/// stops `area` shows; `None` when `area` doesn't show that many.
fn stop_line_in(
    state: &ViewState,
    area: &StopArea,
    finder: &StopFinder<'_>,
) -> Option<std::ops::Range<usize>> {
    stop_line_rows(
        &state.rendered_lines,
        area.rows.clone(),
        row_content_column(state.show_timing),
        shown_rank_of_current_stop(state),
        finder.stop_line_test(state.search_stops.rule?),
    )
}

/// The current stop's rank among the stops drawn before it in its rows. With
/// thinking hidden, only revealed thinking blocks draw, so a thinking stop
/// counts the earlier stops in its entry's revealed thinking blocks alone.
fn shown_rank_of_current_stop(state: &ViewState) -> usize {
    let stops = &state.search_stops;
    let Some(current) = stops.current_index() else {
        return 0;
    };
    let stop = &stops.stops[current];
    if stop.kind != StopBlockKind::Thinking || state.show_thinking {
        return stop.rank;
    }
    stops.stops[..current]
        .iter()
        .rev()
        .take_while(|earlier| earlier.place.entry_index == stop.place.entry_index)
        .filter(|earlier| {
            earlier.kind == StopBlockKind::Thinking
                && state.revealed_blocks.contains(&earlier.place)
        })
        .count()
}

/// The rows the current stop shows on: `line_rows`, its line's, or else the
/// first row of `area`, its block's; none without an area.
fn current_stop_rows(
    area: Option<&StopArea>,
    line_rows: Option<std::ops::Range<usize>>,
) -> std::ops::Range<usize> {
    match (line_rows, area) {
        (Some(line_rows), _) => line_rows,
        (None, Some(area)) => area.rows.start..area.rows.start + 1,
        (None, None) => 0..0,
    }
}

/// The shown rows' call inputs and results by block, and the rows each
/// message's calls draw on: built once for each render's rows, so a step
/// onto a stop doesn't scan every call.
#[derive(Clone, Debug, Default)]
pub struct CallIndex {
    blocks: HashMap<BlockLocation, CallBlockRows>,
    /// By message index: from the first row of the message's first call to
    /// the last row its calls draw on.
    message_calls: HashMap<usize, std::ops::Range<usize>>,
}

/// The rows of a call's input or result, and the call's index in
/// `ViewState::call_ranges` for a call inside an expanded tool run.
#[derive(Clone, Debug)]
struct CallBlockRows {
    rows: std::ops::Range<usize>,
    call: Option<usize>,
}

impl CallIndex {
    /// The index of the calls of an expanded run, `calls`, and the calls the
    /// detail modes drew, `detail_calls`, in the rows `messages` divide.
    fn of(messages: &[MessageRange], calls: &[CallRange], detail_calls: &[DetailCall]) -> Self {
        let mut index = Self::default();
        for call in detail_calls {
            index.add_block(call.input, call.rows.input.clone(), None);
            if let (Some(location), Some(rows)) = (call.result, call.rows.result.clone()) {
                index.add_block(location, rows, None);
            }
            index.add_message_calls(messages, call.rows.touched_rows());
        }
        for (call_index, call) in calls.iter().enumerate() {
            for area in call.areas() {
                index.add_block(area.location, area.rows(), Some(call_index));
            }
            index.add_message_calls(messages, call.rows().touched_rows());
        }
        index
    }

    fn add_block(
        &mut self,
        location: BlockLocation,
        rows: std::ops::Range<usize>,
        call: Option<usize>,
    ) {
        self.blocks.insert(location, CallBlockRows { rows, call });
    }

    /// Extend the call rows of the message whose rows contain the first of
    /// `rows`, a call's, to cover them.
    fn add_message_calls(&mut self, messages: &[MessageRange], rows: std::ops::Range<usize>) {
        let Some(message) = App::message_idx_at_line(messages, rows.start) else {
            return;
        };
        let covered = self.message_calls.entry(message).or_insert(rows.clone());
        covered.start = covered.start.min(rows.start);
        covered.end = covered.end.max(rows.end);
    }
}

fn find_message_idx_or_prev(ranges: &[MessageRange], entry_index: usize) -> Option<usize> {
    if ranges.is_empty() {
        return None;
    }
    match ranges.binary_search_by_key(&entry_index, |m| m.entry_index) {
        Ok(idx) => Some(idx),
        Err(0) => Some(0),
        Err(idx) => Some(idx - 1),
    }
}
