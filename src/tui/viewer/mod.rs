//! Conversation viewer rendering for TUI display.
//!
//! This module renders conversation JSONL files to `Vec<RenderedLine>` for display
//! in the TUI viewer. It produces styled spans that ratatui can render directly,
//! without using ANSI escape codes.

use crate::clock::Zone;
use crate::history::{DisplayEntries, EntryOrigin, RecordedIdentity};
use crate::log_entry::LogEntry;
use chrono::{DateTime, FixedOffset, NaiveDate};
use std::collections::BTreeSet;
use std::path::Path;

use crate::tui::theme::{self, Theme};

mod calls;
mod connectors;
mod days;
mod entry;
mod ledger;
mod links;
mod markdown;
mod output;
mod relocation;
mod rerender;
mod search_rows;
mod stop_texts;
mod style;
mod summary;
mod tail;
mod text_blocks;
mod timing;
mod tools;

pub(crate) use days::{session_dates, short_date};
pub use entry::drawn_block_order;
pub(crate) use links::ConversationLinks;
pub use output::{LineStyle, RenderedLine};
pub use relocation::EntryRelocation;
pub use rerender::{
    MessageInPlace, ReplacedRows, ShownRows, entry_rendering_alone, message_showing,
    render_message_in_place,
};
#[cfg(test)]
pub use search_rows::RowRange;
pub use search_rows::{stop_line_rows, term_highlights};
pub use stop_texts::{StopBlockKind, StopPlace, StopTexts};
pub(crate) use summary::format_coarse_duration;
pub(crate) use tail::{RowsToRender, ShownRender, splice_tail, tail_render_start};
#[cfg(test)]
pub(crate) use tests::fields_differing;
pub use text_blocks::{BlockRows, TextBlock, text_blocks_in};

use calls::{CallRanges, Lanes, top_level_tool_blocks};
use days::DayLabels;
use entry::render_entry;
use summary::{
    PendingToolSummary, RunAuthor, ToolOnlyReply, UserToolEntry, classify_user_tool_entry,
    flush_tool_summary, tool_only_assistant_summary,
};
use tools::make_tool_summary_output_id;

/// Width of the focus gutter indicator (▌ + space)
pub const GUTTER_WIDTH: usize = 2;

const NAME_WIDTH: usize = 9;
/// Width of timestamp prefix when timing is enabled (space + HH:MM + space)
const TIMESTAMP_WIDTH: usize = 7;
/// Width of the ` │ ` between the name column and the content
const SEPARATOR_WIDTH: usize = 3;

/// The columns a row has left for text once the ledger columns — the gutter,
/// the timestamp column while timing is shown, the name and the separator —
/// are taken from `frame_width`. Every wrap in the viewer uses this width.
pub fn content_width(frame_width: usize, show_timing: bool) -> usize {
    frame_width.saturating_sub(ledger_width(show_timing))
}

/// The column a row's content area starts at, counted with the gutter: the
/// space that ends the separator, then the text.
pub fn content_area_column(show_timing: bool) -> usize {
    ledger_width(show_timing) - 1
}

/// The column of a rendered row's text where its content area starts:
/// [`content_area_column`] without the gutter, which the ui draws in front
/// of the row.
pub fn row_content_column(show_timing: bool) -> usize {
    content_area_column(show_timing) - GUTTER_WIDTH
}

fn ledger_width(show_timing: bool) -> usize {
    let timestamp = if show_timing { TIMESTAMP_WIDTH } else { 0 };
    GUTTER_WIDTH + timestamp + NAME_WIDTH + SEPARATOR_WIDTH
}

/// Get the current theme (cached after first detection)
fn th() -> &'static Theme {
    theme::detect_theme()
}

/// Body lines a truncated tool call shows; a body one line over shows whole.
const TRUNCATED_BODY_LINES: usize = 3;
/// Lines a truncated tool result, task report or sub-agent reply shows; a
/// block one line over shows whole.
const TRUNCATED_RESULT_LINES: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolOutputId(pub String);

/// Controls how tool calls and results are displayed
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolDisplayMode {
    #[default]
    Hidden,
    Truncated,
    Full,
}

impl ToolDisplayMode {
    /// Cycle to the next mode: Summary → Truncated → Full → Summary
    pub fn next(self) -> Self {
        match self {
            Self::Hidden => Self::Truncated,
            Self::Truncated => Self::Full,
            Self::Full => Self::Hidden,
        }
    }

    pub fn is_summary(self) -> bool {
        matches!(self, Self::Hidden)
    }

    /// Whether full or truncated tool details should be rendered
    pub fn shows_details(self) -> bool {
        !matches!(self, Self::Hidden)
    }

    /// Whether tools should be included in exported text
    pub fn is_visible(self) -> bool {
        self.shows_details()
    }

    /// Fixed-width label for the status bar (3 chars each)
    pub fn status_label(self) -> &'static str {
        match self {
            Self::Hidden => "sum",
            Self::Truncated => "trn",
            Self::Full => "all",
        }
    }
}

/// Options for rendering a conversation
#[derive(Clone, Debug, PartialEq)]
pub struct RenderOptions {
    pub tool_display: ToolDisplayMode,
    pub show_thinking: bool,
    pub show_timing: bool,
    pub content_width: usize,
    pub expanded_tool_outputs: BTreeSet<ToolOutputId>,
    /// Blocks a search showed while thinking is hidden: a thinking block, or
    /// any block of a sub-agent message or a recap, which then shows whole.
    pub revealed_blocks: BTreeSet<StopPlace>,
    /// False under `--render`: task reports and sub-agent replies render
    /// whole. Tool results ignore it.
    pub can_expand: bool,
    /// The local date the day labels name relative to.
    pub today: NaiveDate,
    /// The zone times and day labels are shown in.
    pub zone: Zone,
}

impl RenderOptions {
    /// True when the sub-agent message or recap at `entry_index` shows:
    /// with thinking shown, or once a search revealed one of its blocks.
    fn shows_thinking_entry(&self, entry_index: usize) -> bool {
        self.show_thinking
            || self
                .revealed_blocks
                .range(StopPlace::first_of(entry_index)..)
                .next()
                .is_some_and(|place| place.entry_index == entry_index)
    }

    /// True when the thinking block at `block_index` of the entry at
    /// `entry_index` shows.
    fn shows_thinking_block(&self, entry_index: usize, block_index: usize) -> bool {
        self.show_thinking
            || self.revealed_blocks.contains(&StopPlace {
                entry_index,
                block_index,
            })
    }
}

/// Tracks the line range of a single message (User or Assistant entry) in the rendered output
#[derive(Clone, Debug)]
pub struct MessageRange {
    /// Index of the JSONL entry (line number in the file, 0-based, counting only parsed entries)
    pub entry_index: usize,
    /// Start line in rendered output (inclusive)
    pub start_line: usize,
    /// End line in rendered output (exclusive, excludes trailing blank)
    pub end_line: usize,
}

impl MessageRange {
    pub fn rows(&self) -> std::ops::Range<usize> {
        self.start_line..self.end_line
    }
}

/// One tool call's input rows and, when a result answers it, its result
/// rows. The two areas need not be adjacent: interleaved calls render every
/// input before the first result.
#[derive(Clone, Debug)]
pub struct CallRange {
    pub input: CallArea,
    pub result: Option<CallArea>,
    /// The lane of a call open beside another (issued while an earlier
    /// call awaited its result, or awaiting its own when a later call was
    /// issued), counted from the first lane cell. `None` for a call open
    /// alone, or never answered.
    pub lane: Option<usize>,
}

impl CallRange {
    pub fn areas(&self) -> impl DoubleEndedIterator<Item = &CallArea> {
        std::iter::once(&self.input).chain(self.result.as_ref())
    }

    /// `None` for the result of a call without one.
    pub fn area(&self, part: CallPart) -> Option<&CallArea> {
        match part {
            CallPart::Invocation => Some(&self.input),
            CallPart::Result => self.result.as_ref(),
        }
    }

    /// Other calls' rows may sit here; empty without a result.
    pub fn input_to_result_gap(&self) -> std::ops::Range<usize> {
        let end = self
            .result
            .as_ref()
            .map_or(self.input.end_line, |result| result.start_line);
        self.input.end_line..end
    }

    pub fn contains_line(&self, line_idx: usize) -> bool {
        self.areas().any(|area| area.contains_line(line_idx))
    }

    pub fn rows(&self) -> ConnectorRows {
        ConnectorRows {
            input: self.input.rows(),
            result: self.result.as_ref().map(CallArea::rows),
            lane: self.lane,
        }
    }

    /// Whether any of the call's rows fall inside `rows`. Input and result are
    /// separate areas, with other calls' rows possibly between them.
    pub fn overlaps(&self, rows: &std::ops::Range<usize>) -> bool {
        self.areas()
            .any(|area| area.start_line < rows.end && area.end_line > rows.start)
    }
}

/// A part of a tool call, focused and copied on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallPart {
    /// The call's header and body rows.
    Invocation,
    /// The rows of the result answering the call.
    Result,
}

/// The rows one tool-output id was rendered to, `end_line` exclusive.
#[derive(Clone, Debug)]
pub struct CallArea {
    pub id: ToolOutputId,
    pub location: BlockLocation,
    pub start_line: usize,
    pub end_line: usize,
}

/// A content block's place in the conversation: the entry's index among the
/// parsed entries and the block's index within that entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockLocation {
    pub entry_index: usize,
    pub block_index: usize,
}

impl CallArea {
    pub fn contains_line(&self, line_idx: usize) -> bool {
        self.rows().contains(&line_idx)
    }

    pub fn rows(&self) -> std::ops::Range<usize> {
        self.start_line..self.end_line
    }
}

/// A call's input rows, result rows and lane: what its connector and the
/// colour of its rule are drawn from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorRows {
    pub input: std::ops::Range<usize>,
    pub result: Option<std::ops::Range<usize>>,
    pub lane: Option<usize>,
}

impl ConnectorRows {
    /// The rows the call's connector and rule colours draw on: from the
    /// input's first row to the end of the input or the result, whichever
    /// is later. A result without rows still covers its first row.
    pub fn touched_rows(&self) -> std::ops::Range<usize> {
        let end = self.result.as_ref().map_or(self.input.end, |result| {
            self.input.end.max(result.end).max(result.start + 1)
        });
        self.input.start..end
    }
}

/// A top-level call the detail modes drew: its rows, and the blocks of its
/// input and result. A render of one entry finds the call again by those
/// blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailCall {
    pub rows: ConnectorRows,
    pub input: BlockLocation,
    pub result: Option<BlockLocation>,
}

impl DetailCall {
    fn of(call: &CallRange) -> Self {
        Self {
            rows: call.rows(),
            input: call.input.location,
            result: call.result.as_ref().map(|result| result.location),
        }
    }
}

/// Result of rendering a conversation
pub struct RenderedConversation {
    pub lines: Vec<RenderedLine>,
    pub messages: Vec<MessageRange>,
    /// The calls of expanded runs, which `]` steps through; empty in the
    /// detail modes.
    pub calls: Vec<CallRange>,
    /// The top-level calls of the detail modes, in the order they were
    /// issued; empty in summary mode.
    pub detail_calls: Vec<DetailCall>,
}

/// Format an ISO 8601 timestamp to HH:MM in `zone`
fn format_timestamp(iso_timestamp: &str, zone: Zone) -> Option<String> {
    // Parse RFC 3339 timestamp (handles timezone offsets) and convert to `zone`
    DateTime::parse_from_rfc3339(iso_timestamp)
        .ok()
        .map(|dt| dt.with_timezone(&zone).format("%H:%M").to_string())
}

#[derive(Debug)]
pub struct RenderableEntry {
    pub entry_index: usize,
    entry: LogEntry,
}

/// A conversation as the viewer reads it: its entries and the
/// `ConversationLinks` built from them.
#[derive(Debug)]
pub struct ParsedConversation {
    entries: Vec<RenderableEntry>,
    /// Where each displayed entry was read, by its `entry_index`.
    origins: Vec<EntryOrigin>,
    /// The identities the links were built from, in record order. The
    /// displayed entries no longer carry them.
    subagent_identities: Vec<RecordedIdentity>,
    links: ConversationLinks,
    /// The lanes of the top-level calls, which the detail modes draw.
    lanes: Lanes,
    /// The earliest and latest message timestamps, for the header's dates.
    activity_span: Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)>,
}

impl ParsedConversation {
    /// A conversation without entries: what the viewer shows of a session
    /// missing from the cache until its refresh finishes.
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            origins: Vec::new(),
            subagent_identities: Vec::new(),
            links: ConversationLinks::default(),
            lanes: Lanes::default(),
            activity_span: None,
        }
    }

    /// The earliest and latest user or assistant message times; `None` when
    /// no message carries one.
    pub fn activity_span(&self) -> Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)> {
        self.activity_span
    }

    /// The count of entries the read returned, file-history snapshots
    /// included: a copy has one entry hash for each.
    pub(crate) fn entry_count(&self) -> usize {
        self.origins.len()
    }

    /// The entry numbered `entry_index` among the displayed entries.
    pub fn entry(&self, entry_index: usize) -> Option<&LogEntry> {
        let position = self
            .entries
            .binary_search_by_key(&entry_index, |parsed| parsed.entry_index)
            .ok()?;
        Some(&self.entries[position].entry)
    }

    /// The place of the call that the sub-agent's result at `result`
    /// answers: the same sub-agent's call before it, with the id the result
    /// names. `None` for a block other than a sub-agent's result.
    pub fn subagent_call_answered_at(&self, result: StopPlace) -> Option<StopPlace> {
        let LogEntry::User {
            message,
            parent_tool_use_id: Some(parent),
            ..
        } = self.entry(result.entry_index)?
        else {
            return None;
        };
        let crate::log_entry::UserContent::Blocks(blocks) = &message.content else {
            return None;
        };
        let crate::log_entry::ContentBlock::ToolResult { tool_use_id, .. } =
            blocks.get(result.block_index)?
        else {
            return None;
        };
        let before = self
            .entries
            .partition_point(|parsed| parsed.entry_index < result.entry_index);
        self.entries[..before].iter().rev().find_map(|parsed| {
            let LogEntry::Assistant {
                message,
                parent_tool_use_id: Some(call_parent),
                ..
            } = &parsed.entry
            else {
                return None;
            };
            if call_parent != parent {
                return None;
            }
            let block_index = message.content.iter().position(|block| {
                matches!(block, crate::log_entry::ContentBlock::ToolUse { id, .. } if id == tool_use_id)
            })?;
            Some(StopPlace {
                entry_index: parsed.entry_index,
                block_index,
            })
        })
    }

    /// Put `tail`'s entries in place of the entries from its first changed
    /// entry on, and return the entries they replace. The entries before the
    /// first changed entry are not decoded again, and their contents are not
    /// copied. The conversation then equals [`parsed_conversation`] over a
    /// whole read of the copy the tail was read from.
    ///
    /// A tail without entries that doesn't replace any entry leaves the
    /// links, the lanes and the activity span as they are.
    ///
    /// Otherwise the links and the lanes are built again from every entry:
    /// the links no longer hold a replaced entry's identity or calls, and a
    /// call before the first changed entry answered in the tail opens beside
    /// the calls after it. The activity span is extended with the tail's
    /// times when no entry is replaced, and found again from every entry
    /// otherwise.
    ///
    /// Panics when the first changed entry is greater than the conversation's
    /// entry count.
    pub(crate) fn extend_with(&mut self, tail: ConversationTail) -> ReplacedEntries {
        let ConversationTail {
            first_changed,
            entries,
            mut origins,
            subagent_identities,
        } = tail;
        if origins.is_empty() && first_changed == self.origins.len() {
            return ReplacedEntries {
                first_changed,
                entries: Vec::new(),
                origins: Vec::new(),
                links: None,
            };
        }
        let kept = self
            .entries
            .partition_point(|parsed| parsed.entry_index < first_changed);
        let replaced_entries = self.entries.split_off(kept);
        let replaced_origins = self.origins.split_off(first_changed);
        EntryOrigin::number_parts_after(&self.origins, &mut origins);
        reserve_for_tail(&mut self.origins, origins.len());
        self.origins.append(&mut origins);

        let kept_identities = self
            .subagent_identities
            .partition_point(|recorded| recorded.entry_index < first_changed);
        self.subagent_identities.truncate(kept_identities);
        self.subagent_identities.extend(subagent_identities);

        let span_before_tail = if replaced_entries.is_empty() {
            self.activity_span
        } else {
            extended_activity_span(None, &self.entries)
        };
        self.activity_span = extended_activity_span(span_before_tail, &entries);
        reserve_for_tail(&mut self.entries, entries.len());
        self.entries.extend(entries);

        let links = links_of_conversation(&self.subagent_identities, &self.entries);
        self.lanes = Lanes::of(top_level_tool_blocks(&self.entries), &links);
        ReplacedEntries {
            first_changed,
            entries: replaced_entries,
            origins: replaced_origins,
            links: Some(std::mem::replace(&mut self.links, links)),
        }
    }
}

/// Free places a list of a conversation's entries gets when a tail outgrows
/// it. The next tails that add entries then fit without moving every kept
/// entry again.
const SPARE_ENTRIES_AFTER_GROWTH: usize = 1024;

/// Make room in `list` for the `tail_len` values of a tail. A list the tail
/// outgrows gets room for the tail and [`SPARE_ENTRIES_AFTER_GROWTH`] more,
/// not twice its capacity.
fn reserve_for_tail<T>(list: &mut Vec<T>, tail_len: usize) {
    if list.capacity() - list.len() < tail_len {
        list.reserve_exact(tail_len + SPARE_ENTRIES_AFTER_GROWTH);
    }
}

/// A newer copy's entries from the first changed entry on, as
/// [`parsed_conversation`] numbers and filters them in a whole read. Each
/// origin's part counts from the tail's first entry until
/// [`ParsedConversation::extend_with`] numbers it after the kept origins.
#[derive(Debug)]
pub struct ConversationTail {
    first_changed: usize,
    entries: Vec<RenderableEntry>,
    /// One origin per entry the read decoded, file-history snapshots
    /// included.
    origins: Vec<EntryOrigin>,
    subagent_identities: Vec<RecordedIdentity>,
}

impl ConversationTail {
    /// The tail of `displayed`, the entries a read decoded from the entry
    /// numbered `first_changed` on.
    pub(crate) fn of(first_changed: usize, displayed: DisplayEntries) -> Self {
        let subagent_identities = displayed
            .subagent_identities
            .into_iter()
            .map(|recorded| RecordedIdentity {
                entry_index: first_changed + recorded.entry_index,
                ..recorded
            })
            .collect();
        Self {
            first_changed,
            entries: renderable_entries(displayed.entries, first_changed),
            origins: displayed.origins,
            subagent_identities,
        }
    }
}

/// The values of a conversation that [`ParsedConversation::extend_with`]
/// replaced: its entries from the first changed entry on with their origins,
/// and its links.
#[derive(Debug)]
pub struct ReplacedEntries {
    first_changed: usize,
    entries: Vec<RenderableEntry>,
    origins: Vec<EntryOrigin>,
    /// `None` when the extension kept the conversation's links.
    links: Option<ConversationLinks>,
}

impl ReplacedEntries {
    /// The index of the first entry the extension replaced.
    pub(crate) fn first_changed(&self) -> usize {
        self.first_changed
    }

    /// The links of `conversation` before the extension that returned these
    /// entries.
    pub(crate) fn links_before<'a>(
        &'a self,
        conversation: &'a ParsedConversation,
    ) -> &'a ConversationLinks {
        self.links.as_ref().unwrap_or(&conversation.links)
    }
}

/// The day in `zone` of the first message with a row at or below `line`, the
/// row the viewer shows at its top, or of the next message after it that
/// carries a timestamp.
pub fn day_at_line(
    conversation: &ParsedConversation,
    messages: &[MessageRange],
    line: usize,
    zone: Zone,
) -> Option<chrono::NaiveDate> {
    let first_shown = messages.partition_point(|message| message.end_line <= line);
    messages[first_shown..].iter().find_map(|message| {
        let timestamp = conversation
            .entry(message.entry_index)?
            .activity_timestamp()?;
        days::day_in(timestamp, &zone)
    })
}

/// A copy of a session as the viewer shows it: its conversation, one hash
/// per entry, and the copy's catalogue row the header shows.
pub struct ViewedConversation {
    pub conversation: ParsedConversation,
    /// By `entry_index`: two reads' hashes show the first changed entry.
    pub entry_hashes: crate::history::sqlite_cache::EntryHashes,
    /// The `entry_index` of each entry of the passage the read was given, in
    /// entry order; empty without a passage.
    #[expect(
        dead_code,
        reason = "no open carries a passage yet: the open at a semantic result's passage reads it"
    )]
    pub passage_entries: Vec<usize>,
    /// `None` when the cache no longer lists the copy.
    pub row: Option<Box<crate::history::Conversation>>,
}

/// The conversation the cache keeps at `address`, its newest copy read
/// through `cache`'s interactive read, for a row whose publication is
/// `publication`, with the entries of the messages in `passage`.
pub fn parse_conversation_file_interactively(
    cache: &crate::history::InteractiveCache,
    address: &crate::history::sqlite_cache::SessionAddress,
    publication: &crate::history::sqlite_cache::Publication,
    passage: Option<crate::agent::refs::MessageRange>,
) -> crate::history::InteractiveRead<ViewedConversation> {
    crate::history::viewed_copy_interactively(cache, address, publication, passage)
        .map(ViewedConversation::from)
}

impl From<crate::history::ViewedCopy> for ViewedConversation {
    fn from(viewed: crate::history::ViewedCopy) -> Self {
        Self {
            conversation: parsed_conversation(viewed.entries),
            entry_hashes: viewed.entry_hashes,
            passage_entries: viewed.passage_entries,
            row: viewed.row,
        }
    }
}

/// A [`crate::history::RereadCopy`] with its entries as the viewer reads
/// them: a whole copy's as a [`ParsedConversation`], a tail's as a
/// [`ConversationTail`].
pub enum RereadConversation {
    /// Every entry of the copy.
    Whole(Box<ViewedConversation>),
    /// The copy's entries from the first changed entry on.
    Tail(ViewedConversationTail),
}

/// A [`ConversationTail`] with one hash per entry of the whole copy and the
/// copy's catalogue row, as a [`ViewedConversation`] has them.
pub struct ViewedConversationTail {
    pub tail: ConversationTail,
    pub entry_hashes: crate::history::sqlite_cache::EntryHashes,
    /// `None` when the cache no longer lists the copy.
    pub row: Option<Box<crate::history::Conversation>>,
}

/// The conversation the cache keeps at `address`, read for a viewer that
/// shows a copy whose entry hashes are `shown`: the tail from the first
/// changed entry on, or the whole copy in the cases
/// [`crate::history::reread_copy_interactively`] reads whole.
pub fn reread_conversation_interactively(
    cache: &crate::history::InteractiveCache,
    address: &crate::history::sqlite_cache::SessionAddress,
    publication: &crate::history::sqlite_cache::Publication,
    shown: &crate::history::sqlite_cache::EntryHashes,
) -> crate::history::InteractiveRead<RereadConversation> {
    use crate::history::RereadCopy;
    crate::history::reread_copy_interactively(cache, address, publication, shown).map(|copy| {
        match copy {
            RereadCopy::Whole(viewed) => RereadConversation::Whole(Box::new(viewed.into())),
            RereadCopy::Tail(tail) => RereadConversation::Tail(ViewedConversationTail {
                tail: ConversationTail::of(tail.first_changed, tail.entries),
                entry_hashes: tail.entry_hashes,
                row: tail.row,
            }),
        }
    })
}

/// A bare file the user names (`--render`, a direct path argument), read by
/// whichever registered format recognises it. The agent's roots come from
/// `environment`; `environment` canonicalises the file's directory and a
/// stored copy's.
pub fn parse_unattributed_conversation_file(
    permit: crate::history::ParsePermit<'_>,
    file_path: &Path,
    environment: &crate::history::provider::RootEnvironment,
) -> std::io::Result<ParsedConversation> {
    let displayed = crate::history::sniffed_display_log_entries(permit, file_path, environment)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(parsed_conversation(displayed))
}

/// Every entry but file-history snapshots, numbered by its place among the
/// displayed entries, with each sub-agent's identity recorded in the
/// `ConversationLinks`.
pub(crate) fn parsed_conversation(displayed: DisplayEntries) -> ParsedConversation {
    let subagent_identities = displayed.subagent_identities;
    let origins = displayed.origins;
    let entries = renderable_entries(displayed.entries, 0);
    let links = links_of_conversation(&subagent_identities, &entries);
    let lanes = Lanes::of(top_level_tool_blocks(&entries), &links);
    let activity_span = extended_activity_span(None, &entries);
    ParsedConversation {
        entries,
        origins,
        subagent_identities,
        links,
        lanes,
        activity_span,
    }
}

/// Every entry of `entries` but file-history snapshots, each numbered by
/// its place in `entries`, the first as `first_index`.
fn renderable_entries(entries: Vec<LogEntry>, first_index: usize) -> Vec<RenderableEntry> {
    entries
        .into_iter()
        .enumerate()
        .filter_map(|(position, entry)| {
            (!matches!(entry, LogEntry::FileHistorySnapshot { .. })).then_some(RenderableEntry {
                entry_index: first_index + position,
                entry,
            })
        })
        .collect()
}

/// The links of a conversation: `identities` in record order, then the
/// calls and answers of `entries`.
fn links_of_conversation(
    identities: &[RecordedIdentity],
    entries: &[RenderableEntry],
) -> ConversationLinks {
    let mut links = ConversationLinks::from_recorded(identities);
    for parsed in entries {
        links.record_entry(&parsed.entry);
    }
    links
}

/// `span`, the earliest and latest message times of the entries before
/// `entries`, extended with the times of `entries`.
fn extended_activity_span(
    span: Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)>,
    entries: &[RenderableEntry],
) -> Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)> {
    entries
        .iter()
        .filter_map(|parsed| DateTime::parse_from_rfc3339(parsed.entry.activity_timestamp()?).ok())
        .fold(span, |span, time| {
            Some(match span {
                Some((earliest, latest)) => (earliest.min(time), latest.max(time)),
                None => (time, time),
            })
        })
}

/// The entries a render covers between two calls of its `keep_going`.
const ENTRIES_BETWEEN_STOP_CHECKS: usize = 256;

/// [`render_parsed_conversation_while`] to its end.
pub fn render_parsed_conversation(
    conversation: &ParsedConversation,
    options: &RenderOptions,
) -> RenderedConversation {
    render_parsed_conversation_while(conversation, options, &|| true)
        .expect("a render that keeps going finishes")
}

/// `conversation` rendered with `options`.
///
/// Calls `keep_going` before the first entry and every
/// [`ENTRIES_BETWEEN_STOP_CHECKS`] entries after it, then before drawing the
/// connectors over the finished rows; `None` once it returns false.
pub fn render_parsed_conversation_while(
    conversation: &ParsedConversation,
    options: &RenderOptions,
    keep_going: &dyn Fn() -> bool,
) -> Option<RenderedConversation> {
    render_entries(
        &conversation.entries,
        &conversation.links,
        &conversation.lanes,
        options,
        keep_going,
    )
}

/// The rows of `conversation`'s entries from the one numbered `entry_index`
/// on, rendered with `options` and counted from the tail's first row: the
/// day label above the entry when the entry starts a day. They equal a
/// whole render's rows from that entry on when no tool run is open across
/// the entry and no call before it is answered at or after it.
///
/// Calls `keep_going` as [`render_parsed_conversation_while`] does; `None`
/// once it returns false.
pub fn render_tail_while(
    conversation: &ParsedConversation,
    options: &RenderOptions,
    entry_index: usize,
    keep_going: &dyn Fn() -> bool,
) -> Option<RenderedConversation> {
    let first = conversation
        .entries
        .partition_point(|parsed| parsed.entry_index < entry_index);
    render_entries_from(
        &conversation.entries,
        &conversation.links,
        &conversation.lanes,
        options,
        first,
        keep_going,
    )
}

/// The id of the tool run whose rows contain the entry numbered
/// `entry_index` once `conversation` renders with `options`; `None` outside
/// summary mode and for an entry outside every run. Renders the entries up
/// to it, as a whole render steps through them, and none after it.
pub fn tool_run_containing(
    conversation: &ParsedConversation,
    options: &RenderOptions,
    entry_index: usize,
) -> Option<ToolOutputId> {
    if !options.tool_display.is_summary() {
        return None;
    }
    let position = conversation
        .entries
        .binary_search_by_key(&entry_index, |parsed| parsed.entry_index)
        .ok()?;
    let mut stepper = RenderStepper::new(
        &conversation.entries,
        &conversation.links,
        &conversation.lanes,
        options,
    );
    for parsed_idx in 0..=position {
        stepper.step(parsed_idx);
    }
    stepper
        .pending_tool_summary
        .filter(|run| run.last_parsed_idx == position)
        .map(|run| run.id)
}

/// `lanes` are the lanes of `entries`' top-level calls.
fn render_entries(
    entries: &[RenderableEntry],
    links: &ConversationLinks,
    lanes: &Lanes,
    options: &RenderOptions,
    keep_going: &dyn Fn() -> bool,
) -> Option<RenderedConversation> {
    render_entries_from(entries, links, lanes, options, 0, keep_going)
}

/// [`render_entries`] of the entries from the one at `first` on.
fn render_entries_from(
    entries: &[RenderableEntry],
    links: &ConversationLinks,
    lanes: &Lanes,
    options: &RenderOptions,
    first: usize,
    keep_going: &dyn Fn() -> bool,
) -> Option<RenderedConversation> {
    let mut stepper = RenderStepper::resuming_at(entries, links, lanes, options, first);
    for parsed_idx in first..entries.len() {
        if (parsed_idx - first).is_multiple_of(ENTRIES_BETWEEN_STOP_CHECKS) && !keep_going() {
            return None;
        }
        stepper.step(parsed_idx);
    }
    let mut rendered = stepper.finish();

    if !keep_going() {
        return None;
    }
    let all_rows = 0..rendered.lines.len();
    connectors::draw_connectors(
        &mut rendered.lines,
        rendered
            .calls
            .iter()
            .map(CallRange::rows)
            .chain(rendered.detail_calls.iter().map(|call| call.rows.clone())),
        options.show_timing,
        all_rows,
    );

    Some(rendered)
}

/// A render of `entries` that steps through them one at a time, in file
/// order: the rows so far, and the state the rows of a later entry depend
/// on.
struct RenderStepper<'a> {
    entries: &'a [RenderableEntry],
    links: &'a ConversationLinks,
    options: &'a RenderOptions,
    /// The agent a collapsed run of received results borrows; `None`
    /// outside summary mode.
    session_agent: Option<&'a str>,
    rendered: RenderedConversation,
    pending_tool_summary: Option<PendingToolSummary>,
    /// The detail modes pair every top-level call of the conversation here.
    /// Summary mode pairs the calls of each expanded run as the run renders,
    /// and its entries return no tool blocks.
    call_ranges: CallRanges<'a>,
    day_labels: DayLabels,
}

impl<'a> RenderStepper<'a> {
    /// `lanes` are the lanes of `entries`' top-level calls.
    fn new(
        entries: &'a [RenderableEntry],
        links: &'a ConversationLinks,
        lanes: &'a Lanes,
        options: &'a RenderOptions,
    ) -> Self {
        Self {
            entries,
            links,
            options,
            session_agent: options
                .tool_display
                .is_summary()
                .then(|| session_agent(entries))
                .flatten(),
            rendered: RenderedConversation {
                lines: Vec::new(),
                messages: Vec::new(),
                calls: Vec::new(),
                detail_calls: Vec::new(),
            },
            pending_tool_summary: None,
            call_ranges: CallRanges::new(lanes),
            day_labels: DayLabels::new(options.show_timing, options.today, options.zone),
        }
    }

    /// A stepper that resumes a render at the entry at `first`, without a
    /// tool run open and without a call recorded. Its day labels start from
    /// the day of the last stamped entry before it.
    fn resuming_at(
        entries: &'a [RenderableEntry],
        links: &'a ConversationLinks,
        lanes: &'a Lanes,
        options: &'a RenderOptions,
        first: usize,
    ) -> Self {
        let mut stepper = Self::new(entries, links, lanes, options);
        stepper
            .day_labels
            .resume_after(entries[..first].iter().map(|parsed| &parsed.entry));
        stepper
    }

    /// Render the entry at `parsed_idx`, the one after the entry stepped
    /// last.
    fn step(&mut self, parsed_idx: usize) {
        let entries = self.entries;
        let parsed = &entries[parsed_idx];
        if let Some(day) = self.day_labels.new_day_at(&parsed.entry) {
            // A run ends at midnight: the label sits between its rows and the
            // next day's.
            self.flush_tool_summary();
            self.day_labels.mark(&mut self.rendered.lines, day);
        }
        if self.options.tool_display.is_summary()
            && try_extend_or_start_pending_summary(
                &mut self.rendered,
                &mut self.pending_tool_summary,
                entries,
                self.links,
                parsed_idx,
                self.options,
                self.session_agent,
            )
        {
            return;
        }

        // Rendering before the flush keeps a tool run open across entries
        // that produce no output under the current options (Codex usage
        // metadata, thinking-only entries with thinking off); otherwise each
        // such entry would split the run into one summary row per call.
        let mut entry_lines = Vec::new();
        let tool_blocks = render_entry(
            &mut entry_lines,
            parsed.entry_index,
            &parsed.entry,
            self.options,
            self.links,
            &self.call_ranges,
        );
        // A tool block without rows still closes its call.
        if entry_lines.is_empty() && tool_blocks.is_empty() {
            return;
        }

        self.flush_tool_summary();

        let first_row = self.rendered.lines.len();
        append_entry_with_range(
            &mut self.rendered.lines,
            &mut self.rendered.messages,
            parsed,
            entry_lines,
        );
        for block in tool_blocks {
            self.call_ranges.record(block.offset_by(first_row));
        }
    }

    fn flush_tool_summary(&mut self) {
        flush_tool_summary(
            &mut self.rendered,
            &mut self.pending_tool_summary,
            self.entries,
            self.links,
            self.options,
        );
    }

    /// The rows of every entry stepped, once the open run renders and a last
    /// day label without rows after it is removed. The connectors aren't
    /// drawn yet.
    fn finish(mut self) -> RenderedConversation {
        self.flush_tool_summary();
        self.day_labels.drop_unfollowed(&mut self.rendered.lines);
        // `]` steps through the calls of an expanded run. Keep the detail
        // modes' calls apart, without ids: `]` steps through their messages.
        self.rendered.detail_calls = self
            .call_ranges
            .into_calls()
            .iter()
            .map(DetailCall::of)
            .collect();
        self.rendered
    }

    /// A stepper that replays the tool run the entry at `first` opens, as a
    /// whole render steps through it. It counts the first entry's day as
    /// current, because the day label a whole render adds there sits above
    /// the run, outside its rows.
    fn replaying_run_from(
        entries: &'a [RenderableEntry],
        links: &'a ConversationLinks,
        lanes: &'a Lanes,
        options: &'a RenderOptions,
        first: usize,
    ) -> Self {
        let mut stepper = Self::new(entries, links, lanes, options);
        stepper
            .day_labels
            .resume_after(entries[..=first].iter().map(|parsed| &parsed.entry));
        stepper
    }

    /// True while the tool run that the entry at `first` opened is open.
    fn is_run_open_from(&self, first: usize) -> bool {
        self.pending_tool_summary
            .as_ref()
            .is_some_and(|run| run.first_parsed_idx == first)
    }

    /// End the replay of the tool run that the entry at `first` opened, and
    /// return the run's rows. The run renders when the entries ended before
    /// it closed. A run that the closing entry opened isn't rendered, so its
    /// calls stay out. `None` when no message rendered.
    fn finish_run(mut self, first: usize) -> Option<ReplayedRun> {
        if self.is_run_open_from(first) {
            self.flush_tool_summary();
        }
        let RenderedConversation {
            mut lines,
            messages,
            calls,
            ..
        } = self.rendered;
        let range = messages.into_iter().next()?;
        lines.truncate(range.end_line + 1);
        Some(ReplayedRun {
            lines,
            range,
            calls,
        })
    }
}

/// The rows of a tool run replayed alone, and the blank row after them; its
/// range and its calls, counted from its first row.
struct ReplayedRun {
    lines: Vec<RenderedLine>,
    range: MessageRange,
    calls: Vec<CallRange>,
}

/// The agent whose session this is, named by the first top-level reply that
/// names one. A run of results the agent received carries no agent of its own,
/// so it borrows the session's; with no reply naming one, the run takes the
/// default label, as an unnamed assistant entry does.
fn session_agent(entries: &[RenderableEntry]) -> Option<&str> {
    entries.iter().find_map(|parsed| match &parsed.entry {
        LogEntry::Assistant {
            agent,
            parent_tool_use_id: None,
            ..
        } => agent.as_deref(),
        _ => None,
    })
}

/// Handle a parsed entry while in summary tool-display mode.
///
/// Returns `true` when the entry was absorbed into (or started) a pending
/// summary group and should be skipped by the normal render path.
fn try_extend_or_start_pending_summary(
    rendered: &mut RenderedConversation,
    pending: &mut Option<PendingToolSummary>,
    entries: &[RenderableEntry],
    links: &ConversationLinks,
    parsed_idx: usize,
    options: &RenderOptions,
    session_agent: Option<&str>,
) -> bool {
    let parsed = &entries[parsed_idx];
    let entry_index = parsed.entry_index;
    let entry = &parsed.entry;

    if let Some(ToolOnlyReply {
        parent_id,
        agent,
        timestamp,
        summary,
    }) = tool_only_assistant_summary(entry, entry_index, options)
    {
        extend_or_start(
            rendered,
            pending,
            entries,
            links,
            options,
            PendingToolSummary::opening(
                RunAuthor::Agent(agent.map(str::to_string)),
                entry_index,
                parsed_idx,
                parent_id,
                timestamp,
                summary,
            ),
        );
        return true;
    }

    match classify_user_tool_entry(entry, entry_index, options, session_agent) {
        Some(UserToolEntry::Opens {
            author,
            parent_id,
            timestamp,
            summary,
        }) => {
            extend_or_start(
                rendered,
                pending,
                entries,
                links,
                options,
                PendingToolSummary::opening(
                    author,
                    entry_index,
                    parsed_idx,
                    parent_id,
                    timestamp,
                    summary,
                ),
            );
            true
        }
        Some(UserToolEntry::AnswersOpenRun { parent_id }) => {
            if let Some(run) = pending
                .as_mut()
                .filter(|run| run.absorbs_results_from(parent_id))
            {
                run.absorb(parsed_idx, entry.timestamp());
            }
            true
        }
        None => false,
    }
}

/// Extend the open run with `candidate`, or flush it and let `candidate` open
/// the next one.
fn extend_or_start(
    rendered: &mut RenderedConversation,
    pending: &mut Option<PendingToolSummary>,
    entries: &[RenderableEntry],
    links: &ConversationLinks,
    options: &RenderOptions,
    candidate: PendingToolSummary,
) {
    match pending {
        Some(run) if run.extends(&candidate) => {
            run.absorb(candidate.last_parsed_idx, candidate.ended_at.as_deref());
            run.summary.merge(candidate.summary);
        }
        _ => {
            flush_tool_summary(rendered, pending, entries, links, options);
            *pending = Some(candidate);
        }
    }
}

/// Append one parsed entry's rendered lines and, if the entry is a navigable
/// message, a `MessageRange` that excludes any trailing blank line.
fn append_entry_with_range(
    lines: &mut Vec<RenderedLine>,
    messages: &mut Vec<MessageRange>,
    parsed: &RenderableEntry,
    entry_lines: Vec<RenderedLine>,
) {
    let entry_index = parsed.entry_index;
    let is_message = matches!(
        parsed.entry,
        LogEntry::User { .. } | LogEntry::Assistant { .. }
    );

    let start_line = lines.len();
    lines.extend(entry_lines);
    let end_line = lines.len();

    if !is_message {
        return;
    }
    if let Some(range) =
        message_range_excluding_trailing_blank(lines, start_line, end_line, entry_index)
    {
        messages.push(range);
    }
}

/// If the rendered slice produced any non-blank lines, return a
/// `MessageRange` whose `end_line` excludes a trailing blank.
fn message_range_excluding_trailing_blank(
    lines: &[RenderedLine],
    start_line: usize,
    end_line: usize,
    entry_index: usize,
) -> Option<MessageRange> {
    if end_line <= start_line {
        return None;
    }
    let effective_end = if lines.get(end_line - 1).is_some_and(|l| l.spans.is_empty()) {
        end_line - 1
    } else {
        end_line
    };
    if effective_end <= start_line {
        return None;
    }
    Some(MessageRange {
        entry_index,
        start_line,
        end_line: effective_end,
    })
}

/// Push a blank row after `lines` unless they are empty or already end with
/// one. A block without rows then leaves one blank row between its
/// neighbours, and an entry's or a run's rows start with a non-blank row
/// and end with one blank row, because an entry or a run renders again
/// alone, without the rows around it (see `render_message_in_place`).
fn push_separator(lines: &mut Vec<RenderedLine>) {
    if lines.last().is_some_and(|line| !line.spans.is_empty()) {
        lines.push(RenderedLine::new(vec![]));
    }
}

#[cfg(test)]
mod tests;
