use crate::agent::address::{HitContext, MessageAddresses};
use crate::agent::call_links::{AnsweredCall, Call, CallAddress, CallLinks, numbered_calls};
use crate::agent::diagnostic::AgentError;
use crate::agent::diagnostic::{
    AgentWarning, budget_beside_warnings, format_warning_records, warning_atoms, warning_chars,
};
use crate::agent::hidden_parts::HiddenParts;
use crate::agent::record_writer::{
    CallCopy, CallRecord, CallResultRecord, HiddenRecord, MessageRecord, MessageRuns,
    OverBudgetRecord, RecordSize, RecordWriter, call_record_start, call_result_record_start,
    continue_read_record, conversation_record, handles_field, message_record_start, read_record,
};
use crate::agent::refs::{CallRange, MessageRange, ResolvedConversation, ThreadRange};
use crate::agent::sanitize::sanitize_agent_text;
use crate::agent::subagents::{Handle, SubagentHandles, SubagentTag, Subagents};
use crate::agent::time_span::{
    Day, DayRecords, RangeSpans, RecordTime, TimeSpan, output_offset, time_atoms, tz_atom,
};
use crate::agent::transcript::{
    AgentMessage, AgentMessagePart, AgentMessageRole, AgentTranscript, CallLines,
    tool_call_read_text, tool_result_texts,
};
use crate::agent::visibility::ContentVisibility;
use crate::clock::Zone;
use crate::error::Result;
use crate::time_filter::TimeFilter;
use chrono::{DateTime, FixedOffset};
use serde_json::Value;
use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::str::FromStr;

const OUTLINE_SHORT_MESSAGE_LIMIT: usize = 20;
/// Visible messages per outline segment when the budget holds them; a
/// smaller budget gets larger segments.
const OUTLINE_MIN_SEGMENT_SIZE: usize = 10;
const SNIPPET_LIMIT: usize = 80;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MessageLineRange {
    pub start: usize,
    /// `None` for an open end, `K..`: the message's last line.
    pub end: Option<usize>,
}

impl std::fmt::Display for MessageLineRange {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}..", self.start)?;
        match self.end {
            Some(end) => write!(formatter, "{end}"),
            None => Ok(()),
        }
    }
}

impl FromStr for MessageLineRange {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let (start, end) = value
            .split_once("..")
            .ok_or_else(|| "line range must use START..END or START..".to_string())?;
        let number = |text: &str| {
            text.parse::<usize>()
                .map_err(|_| "line range must contain positive integers".to_string())
        };
        let start = number(start)?;
        let end = match end {
            "" => None,
            end => Some(number(end)?),
        };
        if start == 0 || end == Some(0) {
            return Err("line range starts at line 1".to_string());
        }
        if end.is_some_and(|end| start > end) {
            return Err("line range start must not exceed its end".to_string());
        }
        Ok(Self { start, end })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadSlice {
    Lines(MessageLineRange),
    /// `--match`: `texts` in the order typed; a line matches when it
    /// contains any of them.
    Match {
        texts: Vec<String>,
        context: MatchContext,
    },
}

/// The content lines a `--match` slice shows before and after each
/// matching line: `-B`, `-A` and `-C` of `agent read`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MatchContext {
    pub before: usize,
    pub after: usize,
}

impl MatchContext {
    /// ` context=3`, or ` before-context=1 after-context=5` when the two
    /// sides differ.
    fn atoms(self) -> String {
        if self.before == self.after {
            format!(" context={}", self.before)
        } else {
            format!(
                " before-context={} after-context={}",
                self.before, self.after
            )
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtocolOptions {
    pub budget: Option<usize>,
    pub tools: bool,
    pub tool_results: bool,
    pub thinking: bool,
    pub subagents: bool,
    /// Reads and outlines hold only the messages inside it.
    pub window: TimeFilter,
}

impl ProtocolOptions {
    /// Every part shown, inside `window`, without a budget.
    pub const fn every_part(window: TimeFilter) -> Self {
        Self {
            budget: None,
            tools: true,
            tool_results: true,
            thinking: true,
            subagents: true,
            window,
        }
    }

    pub fn visibility(self) -> ContentVisibility {
        ContentVisibility {
            tools: self.tools,
            tool_results: self.tool_results,
            thinking: self.thinking,
            subagents: self.subagents,
        }
    }

    /// The options, also showing what `visibility` shows.
    fn showing(mut self, visibility: ContentVisibility) -> Self {
        self.tools |= visibility.tools;
        self.tool_results |= visibility.tool_results;
        self.thinking |= visibility.thinking;
        self.subagents |= visibility.subagents;
        self
    }
}

#[derive(Clone, Debug)]
pub struct ReadRequest<'a> {
    pub resolved: &'a ResolvedConversation,
    pub transcript: &'a AgentTranscript,
    pub range: Option<MessageRange>,
    /// A sub-agent read alone: its messages, and without `range` its launch
    /// and its reports too. With `range` (`REF:s3:m2..m5`), its messages in
    /// that range.
    pub subagent: Option<Handle>,
    /// The calls read alone, in the message `range` names, with the
    /// messages containing their results.
    pub call: Option<CallRange>,
    /// The thread's last message, when the ref's range ended past it and
    /// was shortened to it: `last=` in the header.
    pub shortened_to: Option<ThreadRange>,
    /// The messages `-B`, `-A` and `-C` add around `call` and its results.
    pub context_around_calls: Option<HitContext>,
}

impl ReadRequest<'_> {
    /// The read's `options`, with the flags the request implies: a
    /// sub-agent read alone shows its messages, a read of one message
    /// (`REF:mN`, `--anchor`) or one call (`REF:mN.K`) shows it whoever
    /// wrote it, and a read of calls shows them and their results.
    fn options(&self, options: ProtocolOptions) -> ProtocolOptions {
        let mut options = self.context_options(options);
        if self.call.is_some() {
            options.tools = true;
            options.tool_results = true;
        }
        options
    }

    /// The read's `options` with `--subagents` when the request names a
    /// sub-agent or one of its messages: the base of [`Self::options`], and
    /// the options of the messages `context_around_calls` adds.
    fn context_options(&self, mut options: ProtocolOptions) -> ProtocolOptions {
        options.subagents |= self.subagent.is_some() || self.names_a_subagents_message();
        options
    }

    /// True when the request names one message, or a call in it, and a
    /// sub-agent wrote that message.
    fn names_a_subagents_message(&self) -> bool {
        self.named_message()
            .is_some_and(|message| message.parent_tool_use_id.is_some())
    }

    /// The one message the request names: the message of a one-message
    /// range (`REF:s3:m2`, `--anchor`), or the session's own message of a
    /// range containing one with the sub-agent messages written during it
    /// (`REF:m7`).
    fn named_message(&self) -> Option<&AgentMessage> {
        let range = self.range?;
        let messages = &self.transcript.messages;
        let start = messages.partition_point(|message| message.ordinal < range.start);
        let end = messages.partition_point(|message| message.ordinal <= range.end);
        let in_range = &messages[start..end];
        if range.is_single() {
            return in_range.first();
        }
        if self.subagent.is_some() {
            return None;
        }
        match in_range
            .iter()
            .filter(|message| message.subagent.is_none())
            .collect::<Vec<_>>()[..]
        {
            [own] => Some(own),
            _ => None,
        }
    }

    /// Each call of `message` whole when read alone, or when `message` is the
    /// message at `shown_alone`, which the read shows as a read of it alone
    /// does; collapsed otherwise.
    fn call_lines(&self, message: &AgentMessage, shown_alone: Option<usize>) -> CallLines {
        if shown_alone == Some(message.ordinal) || self.call.is_some() {
            CallLines::Whole
        } else {
            CallLines::Collapsed
        }
    }

    /// The calls read alone when `message` contains them.
    fn call_in(&self, message: &AgentMessage) -> Option<CallRange> {
        self.call
            .filter(|_| self.called_message() == Some(message.ordinal))
    }

    /// The ordinal of the message whose call the request reads alone. A
    /// call ref's range is its message's group, which starts before m1 at
    /// the sub-agent messages written earlier.
    fn called_message(&self) -> Option<usize> {
        self.call?;
        self.named_message().map(|message| message.ordinal)
    }
}

#[derive(Clone, Debug)]
pub struct ProtocolHit {
    pub conversation_full_ref: Option<String>,
    pub range: MessageRange,
    /// The sub-agent of a `--hit sN:mA..mB`: its messages alone are the
    /// hit. `None` for the session's own messages.
    pub subagent: Option<Handle>,
}

impl ProtocolHit {
    /// True when `entry` is of the hit's conversation and, for a
    /// sub-agent's hit, contains that sub-agent's messages.
    fn is_of_hit_thread(&self, entry: &ReadEntry<'_>) -> bool {
        self.conversation_full_ref
            .as_deref()
            .is_none_or(|target| entry.conversation().resolved.reference.full_ref() == target)
            && self.subagent.is_none_or(|handle| {
                entry
                    .subagent()
                    .is_some_and(|subagent| subagent.handle == handle)
            })
    }
}

/// The messages a read keeps first when its budget cannot hold every message.
#[derive(Clone, Debug)]
pub enum ReadPriority {
    Start,
    Hit(ProtocolHit),
    /// The read's start, for a `--hit` outside the read's messages.
    /// `hit-outside=` names the hit's address, normalised: `--hit
    /// <uuid>:m9` prints `ch_…:m9`, and `--hit m9..m9` prints `m9`.
    OutsideHit(String),
    /// Each request's last N shown messages, and each request's end first.
    Tail(NonZeroUsize),
}

impl ReadPriority {
    /// The count of a `--tail` read; `None` for another priority.
    fn tail(&self) -> Option<NonZeroUsize> {
        match self {
            Self::Tail(count) => Some(*count),
            _ => None,
        }
    }
}

/// A conversation a read or an outline shows, with the addresses its records
/// print for its messages.
#[derive(Clone, Copy, Debug)]
struct ReadConversation<'a> {
    resolved: &'a ResolvedConversation,
    addresses: &'a MessageAddresses,
    /// The sub-agent a read of `REF:sN` names. Its legend record prints with
    /// the read's records, also when none of its messages shows.
    subagent: Option<&'a SubagentTag>,
    /// The range the read's request names, `None` for a whole session or
    /// sub-agent.
    range: Option<MessageRange>,
    /// The ordinal of the message of the calls the read's request names,
    /// and those calls.
    calls: Option<(usize, CallRange)>,
}

impl ReadConversation<'_> {
    /// The ref of the read's request: `ch_…:m2.1`, `ch_…:m2..m8`,
    /// `ch_…:s3:m2..m5`, `ch_…:s3`, or the session's ref for a whole session.
    fn request_reference(&self) -> String {
        let canonical = self.resolved.reference.canonical();
        match (self.calls, self.range, self.subagent) {
            (Some((ordinal, calls)), _, _) => format!(
                "{canonical}:{}",
                self.addresses.calls(ordinal, calls.first, calls.last)
            ),
            (None, Some(range), _) => format!(
                "{canonical}:{}",
                self.addresses.range(range.start, range.end)
            ),
            (None, None, Some(subagent)) => format!("{canonical}:s{}", subagent.handle),
            (None, None, None) => canonical,
        }
    }
}

#[derive(Clone, Debug)]
struct RenderedMessage<'a> {
    conversation: ReadConversation<'a>,
    message: &'a AgentMessage,
    times: Option<TimeSpan>,
    content: MessageContent<'a>,
    /// The content a budget truncated, shown in place of `content`.
    truncation: Option<Truncation>,
    slice: Option<String>,
    /// The number of lines a `--match` slice matched; `None` without one.
    matched_lines: Option<usize>,
    /// For a shown message whose only match is in a hidden part, the flags
    /// that show that match: the message prints its record without content
    /// lines and counts as a hidden message that matches.
    hidden_match: Option<ContentVisibility>,
    /// In a `--match` read, the read that
    /// continues from this message when a budget leaves it out.
    slice_continuation: Option<SliceContinuation>,
    /// `anchor=` on the record of a one-message read.
    anchor: Option<String>,
    /// The calls in other messages that its shown results answer: `call=`.
    answered: Vec<AnsweredCall<'a>>,
    /// True when the message prints a record of its own. A message with a
    /// body always does.
    has_own_record: bool,
    /// True when the message shows the calls of a call's address: it doesn't
    /// print a record of its own, and its first record carries its slice.
    shows_addressed_calls: bool,
    /// The read's flags, repeated in the read an `over-budget` record names.
    visibility: ContentVisibility,
    /// The sub-agent the message belongs to, in position 2.
    subagent: Option<SubagentTag>,
    /// The sub-agent whose report or finish notice it carries: `from=`.
    from: Option<Handle>,
    /// The zone its records show their times in.
    zone: Zone,
}

impl<'a> RenderedMessage<'a> {
    fn source_word(&self) -> &'static str {
        source_word(self.message, !self.answered.is_empty())
    }

    /// Name the sub-agents of `subagents` the message and its calls belong
    /// to, launch, send to and report from.
    fn name_subagents(&mut self, subagents: &Subagents) {
        let ordinal = self.message.ordinal;
        self.subagent = subagents.tag_of(ordinal);
        self.from = subagents.reporter_of(ordinal);
        for call in &mut self.content.calls {
            call.launches = subagents.launched_by(call.address);
            call.target = subagents.targeted_by(call.address);
        }
    }

    /// Show the message's `calls` alone, with their results when the
    /// message contains them, for a read of those calls. Their lines keep the
    /// message's numbers, so an omission names the lines `--lines` reads.
    fn keep_calls_alone(&mut self, calls: CallRange) {
        let content = &self.content;
        debug_assert!(
            matches!(content.numbering, LineNumbering::Own),
            "a call read alone shows the call's whole text, without a slice"
        );
        let is_kept = |owner| match content.block_source(owner) {
            BlockSource::Call(call) | BlockSource::Result(call) => calls.contains(call.number),
            BlockSource::Body => false,
        };
        let line_numbers = content
            .blocks
            .iter()
            .filter(|block| is_kept(block.owner))
            .flat_map(|block| block.first_line + 1..=block.first_line + block.lines)
            .map(Some)
            .collect();
        let (kept_calls, results) = content.calls_and_results_where(|call| calls.contains(call));
        self.content = MessageContent::new(
            String::new(),
            kept_calls,
            results,
            LineNumbering::Part(line_numbers),
        );
        self.answered.clear();
        self.has_own_record = false;
        self.shows_addressed_calls = true;
    }

    /// The message without its `calls` and their results; `None` when
    /// nothing else of it shows.
    fn without_calls(mut self, calls: CallRange) -> Option<Self> {
        let content = &self.content;
        let (other_calls, other_results) =
            content.calls_and_results_where(|call| !calls.contains(call));
        if content.body.is_empty() && other_calls.is_empty() && other_results.is_empty() {
            return None;
        }
        self.content = MessageContent::new(
            content.body.clone(),
            other_calls,
            other_results,
            content.numbering.clone(),
        );
        self.has_own_record = self.content.has_body_block();
        Some(self)
    }

    /// Keep the message's record without content lines, for a shown message
    /// whose only match is in a hidden part: `flags` show that match.
    fn keep_record_of_hidden_match(&mut self, flags: ContentVisibility) {
        self.hidden_match = Some(flags);
        self.slice = None;
        self.anchor = None;
    }

    /// Give a message without a body a record of its own, without
    /// content lines, when the record carries an atom: a source word, a
    /// hidden part, or the anchor of a one-message read.
    fn keep_own_record_with_atoms(&mut self, hidden: &HiddenParts<'_>) {
        self.has_own_record |=
            !self.source_word().is_empty() || hidden.has_message_atoms() || self.anchor.is_some();
    }

    /// Each timed record the message prints, its content truncated to
    /// `truncation`: its own, then each printed call's.
    fn printed_record_times(
        &self,
        truncation: Option<&Truncation>,
    ) -> impl Iterator<Item = TimeSpan> + '_ {
        let content = &self.content;
        let own = self.has_own_record.then_some(self.times);
        let calls_and_results =
            content
                .printed_blocks(kept_chars(truncation))
                .filter_map(|block| match block.owner {
                    BlockOwner::Message => None,
                    BlockOwner::Call(call) => Some(content.calls[call].time),
                    BlockOwner::Result(result) => Some(content.results[result].time),
                });
        own.into_iter().chain(calls_and_results).flatten()
    }

    /// The days of the message's first and last timed records, its content
    /// truncated to `truncation`.
    fn days(&self, truncation: Option<&Truncation>) -> EntryDays {
        let mut days = self
            .printed_record_times(truncation)
            .map(|span| RecordTime::of(span, self.zone).day());
        let first = days.next();
        (first, days.last().or(first))
    }

    /// The message's records and content lines, the content truncated to
    /// `truncation`.
    fn write<'e>(
        &'e self,
        hidden: &HiddenParts<'_>,
        truncation: Option<&Truncation>,
        writer: &mut RecordWriter<'e>,
    ) {
        let content = &self.content;
        let kept_chars = kept_chars(truncation);
        let lines = truncation.map_or_else(
            || content.text.split('\n').collect(),
            |truncation| truncation.lines(),
        );
        if self.has_own_record && !content.has_body_block() {
            writer.write_message_record(&self.record(hidden), &[], None);
        }
        let mut slice_atoms = match (&self.slice, self.has_own_record) {
            (Some(slice), false) => format!(" slice={slice}"),
            _ => String::new(),
        };
        for block in content.printed_blocks(kept_chars) {
            let repeatable = block.first_char + block.chars <= kept_chars && self.slice.is_none();
            let end = (block.first_line + block.lines).min(lines.len());
            let block_lines = &lines[block.first_line.min(end)..end];
            match block.owner {
                BlockOwner::Message => writer.write_message_record(
                    &self.record(hidden),
                    block_lines,
                    repeatable.then_some(content.body.as_str()),
                ),
                BlockOwner::Call(call) => {
                    let call = &content.calls[call];
                    let copy = if repeatable {
                        call.copy
                    } else {
                        CallCopy::Truncated
                    };
                    writer.write_call_record(
                        &call.record(self.subagent.as_ref()),
                        block_lines,
                        copy,
                        &std::mem::take(&mut slice_atoms),
                    );
                }
                BlockOwner::Result(result) => writer.write_call_result_record(
                    &content.results[result].record(),
                    block_lines,
                    &std::mem::take(&mut slice_atoms),
                ),
            }
        }
        if let Some(omission) = truncation.and_then(|truncation| truncation.omission.as_ref()) {
            let reference = self.conversation.resolved.reference.canonical();
            writer.write_over_budget_records(&self.over_budget_record(&reference, omission));
        }
    }

    fn record(&self, hidden: &HiddenParts<'_>) -> MessageRecord<'_> {
        let slice = self
            .slice
            .as_ref()
            .map(|slice| format!(" slice={slice}"))
            .unwrap_or_default();
        let anchor = self
            .anchor
            .as_ref()
            .map(|anchor| format!(" anchor={anchor}"))
            .unwrap_or_default();
        MessageRecord {
            ordinal: self.message.ordinal,
            subagent: self.subagent.as_ref(),
            source_word: self.source_word(),
            time: self.times,
            from: self.from,
            answered: &self.answered,
            trailing_atoms: format!("{}{slice}{anchor}", hidden.message_atoms()),
        }
    }

    /// The characters of the message's records and content alone, the
    /// content truncated to `truncation`.
    fn measured_chars(&self, hidden: &HiddenParts<'_>, truncation: Option<&Truncation>) -> usize {
        let mut writer = RecordWriter::measuring(
            self.printed_record_times(truncation).next(),
            self.conversation.addresses,
            self.zone,
        );
        self.write(hidden, truncation, &mut writer);
        writer.into_output().chars().count()
    }

    /// The truncation that keeps the most of the content within `room`, as
    /// `chars` counts the output of each; `None` when the whole content fits.
    /// When no truncation fits, the `over-budget` record alone: a read never
    /// drops content without naming the read that shows it. `chars` counts
    /// at least the characters a truncation keeps.
    fn truncated_to_fit(
        &self,
        room: usize,
        chars: impl Fn(Option<&Truncation>) -> usize,
    ) -> Option<Truncation> {
        let total_chars = self.content.text.chars().count();
        if total_chars == 0 || chars(None) <= room {
            return None;
        }
        let fits = |truncation: &Truncation| chars(Some(truncation)) <= room;
        // The output grows with the characters kept while the same blocks
        // print, but can shrink when a block starts to print: its call
        // leaves `calls=`. Search the truncations printing each set of
        // blocks, the most blocks first.
        let mut last_keep = room.min(total_chars - 1);
        for first_keep in self.content.block_print_starts().rev() {
            if first_keep > last_keep {
                continue;
            }
            let shortest = self.truncation_keeping(first_keep);
            if fits(&shortest) {
                return Some(self.longest_fitting(shortest, last_keep, fits));
            }
            last_keep = first_keep.saturating_sub(1);
        }
        Some(self.truncation_keeping(0))
    }

    /// The truncation keeping the most characters, from `shortest`'s to
    /// `last_keep`, that `fits`; `shortest` fits, and each truncation prints
    /// the same blocks.
    fn longest_fitting(
        &self,
        shortest: Truncation,
        last_keep: usize,
        fits: impl Fn(&Truncation) -> bool,
    ) -> Truncation {
        let mut best = shortest;
        let (mut low, mut high) = (best.kept_chars + 1, last_keep);
        while low <= high {
            let keep = low + (high - low) / 2;
            let candidate = self.truncation_keeping(keep);
            if fits(&candidate) {
                best = candidate;
                low = keep + 1;
            } else {
                high = keep - 1;
            }
        }
        best
    }

    /// The content truncated to its [`TRUNCATION_FLOOR_CHARS`]; `None` for
    /// content no longer than that.
    fn floor_truncation(&self) -> Option<Truncation> {
        (self.content.text.chars().count() > TRUNCATION_FLOOR_CHARS)
            .then(|| self.truncation_keeping(TRUNCATION_FLOOR_CHARS))
    }

    /// The content's first `keep` characters, fewer than it holds, and what
    /// they leave out.
    fn truncation_keeping(&self, keep: usize) -> Truncation {
        Truncation::keeping(&self.content.text, keep, self.content.omission_after(keep))
    }

    /// The fields of the records naming what `omission` leaves out of the
    /// message's content.
    fn over_budget_record<'r>(
        &'r self,
        reference: &'r str,
        omission: &'r Omission,
    ) -> OverBudgetRecord<'r> {
        OverBudgetRecord {
            ordinal: self.message.ordinal,
            reference,
            first_line: omission.first_line,
            last_line: omission.last_line,
            dropped_calls: &omission.dropped_calls,
            visibility: self.visibility,
        }
    }
}

/// The word after a message's address naming what produced it, with its
/// leading space: empty for the agent's own messages and for a tool result
/// linking to its call, ` report` for a hand-back, ` result` for a tool
/// result without that link, and ` user` for any other message that arrived
/// as the user.
fn source_word(message: &AgentMessage, links_to_its_call: bool) -> &'static str {
    match message.role {
        AgentMessageRole::Assistant => "",
        AgentMessageRole::User if message.is_report => " report",
        AgentMessageRole::User if is_tool_result_message(message) => {
            if links_to_its_call {
                ""
            } else {
                " result"
            }
        }
        AgentMessageRole::User => " user",
    }
}

fn is_tool_result_message(message: &AgentMessage) -> bool {
    !message.parts.is_empty()
        && message
            .parts
            .iter()
            .all(|part| matches!(part, AgentMessagePart::ToolResult { .. }))
}

/// The body, the shown calls and the results in their calls' own message of
/// one message, in the order a read prints their records. A budget truncates
/// them as one text, the message's content, and `--lines` numbers its lines.
#[derive(Clone, Debug)]
struct MessageContent<'a> {
    /// The text, thinking and results of calls in other messages, joined by
    /// line breaks.
    body: String,
    calls: Vec<ShownCall<'a>>,
    results: Vec<ShownResult<'a>>,
    /// The blocks joined by line breaks.
    text: String,
    /// The body's block, then the block of each call's text, followed by
    /// the blocks of its results. A message showing calls or results alone has
    /// no body block.
    blocks: Vec<ContentBlock>,
    numbering: LineNumbering,
}

impl<'a> MessageContent<'a> {
    fn new(
        body: String,
        calls: Vec<ShownCall<'a>>,
        results: Vec<ShownResult<'a>>,
        numbering: LineNumbering,
    ) -> Self {
        let mut block_texts = Vec::new();
        if !body.is_empty() || (calls.is_empty() && results.is_empty()) {
            block_texts.push((BlockOwner::Message, body.clone()));
        }
        let mut calls_then_their_results = calls
            .iter()
            .enumerate()
            .map(|(index, call)| (call.address, BlockOwner::Call(index), call.text.clone()))
            .chain(results.iter().enumerate().map(|(index, result)| {
                (
                    result.call.address,
                    BlockOwner::Result(index),
                    result.text.clone(),
                )
            }))
            .collect::<Vec<_>>();
        calls_then_their_results
            .sort_by_key(|&(call, owner, _)| (call.number, matches!(owner, BlockOwner::Result(_))));
        block_texts.extend(
            calls_then_their_results
                .into_iter()
                .map(|(_, owner, text)| (owner, text)),
        );
        Self::of_blocks(body, calls, results, block_texts, numbering)
    }

    /// The content of `block_texts`, each block's text below the record its
    /// owner names.
    fn of_blocks(
        body: String,
        calls: Vec<ShownCall<'a>>,
        results: Vec<ShownResult<'a>>,
        block_texts: Vec<(BlockOwner, String)>,
        numbering: LineNumbering,
    ) -> Self {
        let mut text = String::new();
        let mut blocks = Vec::new();
        let (mut chars, mut lines) = (0, 0);
        for (owner, block_text) in block_texts {
            if !blocks.is_empty() {
                text.push('\n');
                chars += 1;
            }
            let block = ContentBlock {
                owner,
                first_char: chars,
                chars: block_text.chars().count(),
                first_line: lines,
                lines: block_text.split('\n').count(),
            };
            text.push_str(&block_text);
            chars += block.chars;
            lines += block.lines;
            blocks.push(block);
        }
        Self {
            body,
            calls,
            results,
            text,
            blocks,
            numbering,
        }
    }

    fn block_text(&self, block: &ContentBlock) -> String {
        self.text
            .chars()
            .skip(block.first_char)
            .take(block.chars)
            .collect()
    }

    fn has_body_block(&self) -> bool {
        self.blocks
            .first()
            .is_some_and(|block| block.owner == BlockOwner::Message)
    }

    /// The numbering of the content's lines in `read_alone`, the content a
    /// read of the message alone prints with the flags of its `over-budget`
    /// record. A block that read doesn't print is reread from its first line.
    fn numbered_in(&self, read_alone: &MessageContent<'_>) -> LineNumbering {
        let blocks = self
            .blocks
            .iter()
            .map(|block| {
                let printed = read_alone.blocks.iter().find(|printed| {
                    read_alone.block_source(printed.owner) == self.block_source(block.owner)
                });
                printed.map_or(
                    BlockInReadAlone {
                        first_line: 1,
                        prints_same_lines: false,
                    },
                    |printed| BlockInReadAlone {
                        first_line: printed.first_line + 1,
                        prints_same_lines: self.block_text(block) == read_alone.block_text(printed),
                    },
                )
            })
            .collect();
        LineNumbering::InReadAlone {
            blocks,
            last_line: read_alone.text.split('\n').count(),
        }
    }

    /// The content's calls whose number `is_kept` accepts, and their results.
    fn calls_and_results_where(
        &self,
        is_kept: impl Fn(usize) -> bool,
    ) -> (Vec<ShownCall<'a>>, Vec<ShownResult<'a>>) {
        let calls = self
            .calls
            .iter()
            .filter(|call| is_kept(call.address.number))
            .cloned()
            .collect();
        let results = self
            .results
            .iter()
            .filter(|result| is_kept(result.call.address.number))
            .cloned()
            .collect();
        (calls, results)
    }

    /// The part of the message `owner`'s block shows: the body, or the call
    /// or the result of the call at this address.
    fn block_source(&self, owner: BlockOwner) -> BlockSource {
        match owner {
            BlockOwner::Message => BlockSource::Body,
            BlockOwner::Call(call) => BlockSource::Call(self.calls[call].address),
            BlockOwner::Result(result) => BlockSource::Result(self.results[result].call.address),
        }
    }

    /// The blocks a read prints when a truncation keeps the first
    /// `kept_chars` characters: the first block, then each block starting
    /// among the kept characters.
    fn printed_blocks(&self, kept_chars: usize) -> impl Iterator<Item = &ContentBlock> {
        self.blocks
            .iter()
            .enumerate()
            .take_while(move |(index, block)| *index == 0 || block.first_char < kept_chars)
            .map(|(_, block)| block)
    }

    /// The characters a truncation keeps when one more block prints than
    /// with fewer: none for the first block, then one past each later
    /// block's first character, in order.
    fn block_print_starts(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        std::iter::once(0).chain(self.blocks.iter().skip(1).map(|block| block.first_char + 1))
    }

    /// The content of the lines `selected`, numbered as `--lines` numbers
    /// them, each block's lines below its owner's record; `matches` are
    /// marked `>`. A block without a selected line is left out.
    fn sliced(&self, selected: &BTreeSet<usize>, matches: &[usize]) -> Self {
        let lines = self.text.split('\n').collect::<Vec<_>>();
        let mut block_texts = Vec::new();
        let mut numbers = Vec::new();
        for block in &self.blocks {
            let block_lines = block.first_line + 1..=block.first_line + block.lines;
            let in_block = selected
                .iter()
                .copied()
                .filter(|line| block_lines.contains(line));
            let (text, block_numbers) = numbered_lines(&lines, in_block, matches, |line| {
                self.numbering.number_of(line)
            });
            if !block_numbers.is_empty() {
                numbers.extend(block_numbers);
                block_texts.push((block.owner, text));
            }
        }
        let body = match block_texts.first() {
            Some((BlockOwner::Message, text)) => text.clone(),
            _ => String::new(),
        };
        Self::of_blocks(
            body,
            self.calls.clone(),
            self.results.clone(),
            block_texts,
            LineNumbering::Part(numbers),
        )
    }

    /// The lines and call records a truncation keeping the first `keep`
    /// characters, fewer than the content holds, leaves out.
    fn omission_after(&self, keep: usize) -> Omission {
        let mut chars = self.text.chars();
        let newlines_kept = chars
            .by_ref()
            .take(keep)
            .filter(|&char| char == '\n')
            .count();
        let first_omitted = newlines_kept + usize::from(chars.next() == Some('\n'));
        let (first_line, last_line) = self.numbering.reread_lines(self, first_omitted);
        let dropped_calls = self
            .blocks
            .iter()
            .skip(1)
            .filter(|block| block.first_char >= keep)
            .filter_map(|block| match block.owner {
                BlockOwner::Call(call) => Some(self.calls[call].address),
                _ => None,
            })
            .collect();
        Omission {
            first_line,
            last_line,
            dropped_calls,
        }
    }
}

/// The record a block of a message's content belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlockOwner {
    /// The message's own record.
    Message,
    /// The record of the call at this index of the content's calls.
    Call(usize),
    /// The record of the result at this index of the content's results.
    Result(usize),
}

/// The part of a message a block of its content shows, whichever content
/// the block is in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlockSource {
    Body,
    Call(CallAddress),
    Result(CallAddress),
}

/// The span of one block of a message's content: its first character and
/// line in the content's text, and how many it holds.
#[derive(Clone, Copy, Debug)]
struct ContentBlock {
    owner: BlockOwner,
    first_char: usize,
    chars: usize,
    first_line: usize,
    lines: usize,
}

/// The map from the lines of a message's content to the numbering `--lines`
/// reads: the lines of a one-message read, each call whole.
#[derive(Clone, Debug)]
enum LineNumbering {
    /// Line `i` of the content is line `i + 1`.
    Own,
    /// The content shows each call collapsed: a call has fewer lines than
    /// `--lines` counts.
    CallsCollapsed,
    /// The line each line of part of the content shows, as a slice or a call
    /// read alone shows it; `None` for a `...` between a slice's runs.
    Part(Vec<Option<usize>>),
    /// The content shows some of the blocks a read of the message alone
    /// prints with the flags of its `over-budget` record, beside parts those
    /// flags show that it hides: where each block prints in that read, and
    /// that read's last line. A slice doesn't number this content.
    InReadAlone {
        blocks: Vec<BlockInReadAlone>,
        last_line: usize,
    },
}

/// The lines of a read of a message alone where a block of the message's
/// content prints.
#[derive(Clone, Copy, Debug)]
struct BlockInReadAlone {
    /// The block's first line in that read, counting from 1.
    first_line: usize,
    /// True when that read prints the block's lines; false for a call the
    /// content collapses, or a body with fewer parts.
    prints_same_lines: bool,
}

impl LineNumbering {
    /// The number `--lines` reads for the content's line `line`, counting
    /// from 1, in content a slice can number: shown whole, or part of it.
    fn number_of(&self, line: usize) -> usize {
        match self {
            Self::Part(numbers) => numbers.get(line - 1).copied().flatten().unwrap_or(line),
            Self::Own | Self::CallsCollapsed | Self::InReadAlone { .. } => line,
        }
    }

    /// The first and last line, in the numbering `--lines` reads, of the
    /// content from its line `first_omitted` on. A call collapsed in the
    /// content is reread whole.
    fn reread_lines(&self, content: &MessageContent<'_>, first_omitted: usize) -> (usize, usize) {
        match self {
            Self::Own => (first_omitted + 1, content.text.split('\n').count()),
            Self::Part(numbers) => {
                let last = numbers.iter().flatten().copied().max().unwrap_or(1);
                let first = numbers
                    .get(first_omitted..)
                    .and_then(|rest| rest.iter().flatten().next().copied())
                    .unwrap_or(last);
                (first, last)
            }
            Self::CallsCollapsed => {
                let mut next_line = 1;
                let mut first = None;
                for block in &content.blocks {
                    let block_lines = block.first_line..block.first_line + block.lines;
                    if first.is_none() && block_lines.contains(&first_omitted) {
                        first = Some(match block.owner {
                            BlockOwner::Call(_) => next_line,
                            _ => next_line + first_omitted - block.first_line,
                        });
                    }
                    next_line += match block.owner {
                        BlockOwner::Call(call) => content.calls[call].whole_lines,
                        _ => block.lines,
                    };
                }
                let last = next_line - 1;
                (first.unwrap_or(last), last)
            }
            Self::InReadAlone { blocks, last_line } => {
                let first = content
                    .blocks
                    .iter()
                    .zip(blocks)
                    .find_map(|(block, in_read)| {
                        let line_in_block = first_omitted
                            .checked_sub(block.first_line)
                            .filter(|&line| line < block.lines)?;
                        Some(if in_read.prints_same_lines {
                            in_read.first_line + line_in_block
                        } else {
                            in_read.first_line
                        })
                    })
                    .unwrap_or(*last_line);
                (first, *last_line)
            }
        }
    }
}

/// The lines and call records a truncation leaves out of a message's content.
#[derive(Clone, Debug)]
struct Omission {
    /// The first and last omitted line, in the numbering `--lines` reads.
    first_line: usize,
    last_line: usize,
    dropped_calls: Vec<CallAddress>,
}

#[derive(Clone, Debug)]
struct ShownCall<'a> {
    address: CallAddress,
    time: Option<TimeSpan>,
    /// The call's lines the read prints.
    text: String,
    /// `Collapsed` when `text` differs from the whole call, `Whole`
    /// otherwise.
    copy: CallCopy,
    /// The lines of the whole call, which `--lines` numbers.
    whole_lines: usize,
    name: &'a str,
    input: &'a Value,
    /// The messages other than its own holding its result: `result=`.
    results: Vec<usize>,
    /// The sub-agent the call launches: `launches=`.
    launches: Option<Handle>,
    /// The running sub-agent the call sends to: `target=`.
    target: Option<Handle>,
}

impl ShownCall<'_> {
    fn record<'r>(&'r self, subagent: Option<&'r SubagentTag>) -> CallRecord<'r> {
        CallRecord {
            address: self.address,
            subagent,
            time: self.time,
            launches: self.launches,
            target: self.target,
            results: &self.results,
            name: self.name,
            input: self.input,
        }
    }
}

/// A tool result in the message holding its call, printed below the call's
/// address: `m5.1 result 10:00:00`.
#[derive(Clone, Debug)]
struct ShownResult<'a> {
    call: Call<'a>,
    time: Option<TimeSpan>,
    text: String,
}

impl ShownResult<'_> {
    fn record(&self) -> CallResultRecord<'_> {
        CallResultRecord {
            call: self.call,
            time: self.time,
        }
    }
}

/// The characters of a message's content that `truncation` keeps; every one
/// without a truncation.
fn kept_chars(truncation: Option<&Truncation>) -> usize {
    truncation.map_or(usize::MAX, |truncation| truncation.kept_chars)
}

/// A message's content as a budget shortens it.
#[derive(Clone, Debug)]
struct Truncation {
    /// The characters of the content kept, from its start.
    kept_chars: usize,
    /// Those characters, without a line break at their end.
    text: String,
    /// The lines and call records the kept characters leave out; `None` for
    /// a content measured without any of it.
    omission: Option<Omission>,
}

impl Truncation {
    fn empty() -> Self {
        Self {
            kept_chars: 0,
            text: String::new(),
            omission: None,
        }
    }

    /// The first `keep` characters of `text`, leaving out `omission`.
    fn keeping(text: &str, keep: usize, omission: Omission) -> Self {
        let mut kept = text.chars().take(keep).collect::<String>();
        if kept.ends_with('\n') {
            kept.pop();
        }
        Self {
            kept_chars: keep,
            text: kept,
            omission: Some(omission),
        }
    }

    /// The kept lines; none when no character is kept.
    fn lines(&self) -> Vec<&str> {
        if self.kept_chars == 0 {
            Vec::new()
        } else {
            self.text.split('\n').collect()
        }
    }
}

/// A record of `agent read` after its conversation record: a message it
/// shows, or a run of consecutive messages its flags hide whole.
#[derive(Clone, Debug)]
enum ReadEntry<'a> {
    Message {
        rendered: Box<RenderedMessage<'a>>,
        hidden: HiddenParts<'a>,
    },
    Hidden(Box<HiddenRun<'a>>),
}

impl<'a> ReadEntry<'a> {
    fn conversation(&self) -> ReadConversation<'a> {
        match self {
            Self::Message { rendered, .. } => rendered.conversation,
            Self::Hidden(run) => run.conversation,
        }
    }

    fn first_ordinal(&self) -> usize {
        match self {
            Self::Message { rendered, .. } => rendered.message.ordinal,
            Self::Hidden(run) => run.first(),
        }
    }

    fn last_ordinal(&self) -> usize {
        match self {
            Self::Message { rendered, .. } => rendered.message.ordinal,
            Self::Hidden(run) => run.last(),
        }
    }

    /// The ordinals of the entry's messages. A run of a sub-agent's messages
    /// leaves out the other sub-agents' messages between its first and its
    /// last.
    fn messages(&self) -> MessageRuns {
        match self {
            Self::Message { rendered, .. } => {
                MessageRuns::of(rendered.message.ordinal, rendered.message.ordinal)
            }
            Self::Hidden(run) => run.messages.clone(),
        }
    }

    fn hidden(&self) -> &HiddenParts<'a> {
        match self {
            Self::Message { hidden, .. } => hidden,
            Self::Hidden(run) => &run.hidden,
        }
    }

    /// True for a message whose `--match` slice matched a line, for a shown
    /// message whose only match is in a hidden part, and for a run of hidden
    /// messages that match.
    fn has_match(&self) -> bool {
        match self {
            Self::Message { rendered, .. } => {
                rendered.matched_lines.is_some_and(|lines| lines > 0)
                    || rendered.hidden_match.is_some()
            }
            Self::Hidden(run) => run.matched,
        }
    }

    /// The messages a `--match` read counts in `matched-messages=` and
    /// `hidden-matched-messages=`: the messages it shows with a matching
    /// line; the hidden messages that match, and each shown message whose
    /// only match is in a hidden part.
    fn matched_messages(&self) -> MatchedMessages {
        match self {
            _ if !self.has_match() => MatchedMessages::default(),
            Self::Message { rendered, .. } if rendered.hidden_match.is_some() => MatchedMessages {
                shown: 0,
                hidden: 1,
            },
            Self::Message { .. } => MatchedMessages {
                shown: 1,
                hidden: 0,
            },
            Self::Hidden(run) => MatchedMessages {
                shown: 0,
                hidden: run.messages.message_count(),
            },
        }
    }

    fn slice_continuation(&self) -> Option<&SliceContinuation> {
        match self {
            Self::Message { rendered, .. } => rendered.slice_continuation.as_ref(),
            Self::Hidden(run) => run.slice_continuation.as_ref(),
        }
    }

    fn slice_continuation_mut(&mut self) -> &mut Option<SliceContinuation> {
        match self {
            Self::Message { rendered, .. } => &mut rendered.slice_continuation,
            Self::Hidden(run) => &mut run.slice_continuation,
        }
    }

    /// The sub-agent whose messages the entry holds; `None` for the
    /// session's own.
    fn subagent(&self) -> Option<&SubagentTag> {
        match self {
            Self::Message { rendered, .. } => rendered.subagent.as_ref(),
            Self::Hidden(run) => run.subagent.as_ref(),
        }
    }

    /// The sub-agent whose legend record prints with the entry: the one
    /// whose messages it holds, else the one its read names.
    fn legend(&self) -> Option<&SubagentTag> {
        self.subagent().or(self.conversation().subagent)
    }

    /// The run when the entry is a run of a sub-agent's messages that the
    /// read hides because it doesn't show sub-agent messages.
    fn hidden_subagent_run(&self) -> Option<&HiddenRun<'a>> {
        match self {
            Self::Hidden(run) if run.subagent.is_some() && !run.read_flags.subagents => Some(run),
            _ => None,
        }
    }

    /// True when the entry is a [`Self::hidden_subagent_run`] in the group
    /// of `previous`'s last message, `previous` an entry of the same request.
    fn is_hidden_subagent_run_in_group_of(&self, previous: &ReadEntry<'_>) -> bool {
        let Some(run) = self.hidden_subagent_run() else {
            return false;
        };
        let addresses = run.conversation.addresses;
        addresses.group_of(previous.last_ordinal()) == addresses.group_of(run.first())
    }

    fn write<'e>(&'e self, writer: &mut RecordWriter<'e>) {
        match self {
            Self::Message { rendered, hidden } => {
                rendered.write(hidden, rendered.truncation.as_ref(), writer)
            }
            Self::Hidden(run) => run.write(writer),
        }
    }

    /// The characters of the entry's records alone, at full size, without a
    /// leading `day` record.
    fn measured_chars(&self) -> usize {
        match self {
            Self::Message { rendered, hidden } => {
                rendered.measured_chars(hidden, rendered.truncation.as_ref())
            }
            Self::Hidden(run) => {
                let mut writer =
                    RecordWriter::measuring(run.times, run.conversation.addresses, run.zone);
                run.write(&mut writer);
                writer.into_output().chars().count()
            }
        }
    }

    /// The days of the entry's first and last timed records, a message's
    /// content truncated to `truncation`.
    fn days(&self, truncation: Option<&Truncation>) -> EntryDays {
        match self {
            Self::Message { rendered, .. } => rendered.days(truncation),
            Self::Hidden(run) => {
                let day = run.times.map(|span| RecordTime::of(span, run.zone).day());
                (day, day)
            }
        }
    }
}

/// Write the records of the `selected` entries, each run of one
/// conversation's after its `conversation` record and the legend records of
/// the sub-agents the run's entries name. A run whose messages are all hidden
/// ends with the `read` record that shows them.
fn write_entries<'e>(
    writer: &mut RecordWriter<'e>,
    entries: &'e [ReadEntry<'_>],
    selected: &[usize],
) {
    let keeps_every_entry = selected.len() == entries.len();
    for run in selected.chunk_by(|&first, &next| {
        entries[first].conversation().resolved.reference.canonical()
            == entries[next].conversation().resolved.reference.canonical()
    }) {
        let mut subagents = run
            .iter()
            .filter_map(|&index| entries[index].legend())
            .collect::<Vec<_>>();
        subagents.sort_by_key(|subagent| subagent.handle);
        subagents.dedup();
        let conversation = entries[run[0]].conversation();
        writer.enter_conversation(conversation.resolved, conversation.addresses, &subagents);
        for &index in run {
            entries[index].write(writer);
        }
        let spans = run
            .iter()
            .map(|&index| EntrySpan::of(&entries[index]))
            .collect::<Vec<_>>();
        if let Some(recipe) = recipe_showing_hidden_entries(spans.iter(), keeps_every_entry) {
            writer.write_read_record(&recipe.record());
        }
    }
}

/// Messages of one owner, the session or a sub-agent, consecutive in its
/// thread, that do not show text; at least one hides a part. The session's
/// runs are consecutive ordinals; a run of [`HiddenSubagentRuns`] leaves out
/// the other sub-agents' messages between its own.
#[derive(Clone, Debug)]
struct HiddenRun<'a> {
    conversation: ReadConversation<'a>,
    /// The ordinals of its messages.
    messages: MessageRuns,
    hidden: HiddenParts<'a>,
    times: Option<TimeSpan>,
    /// The calls outside the run that its hidden results answer: `calls=`.
    answered: Vec<CallAddress>,
    /// The sub-agent whose messages it holds; `None` for the session's own.
    subagent: Option<SubagentTag>,
    /// The sub-agents its hidden calls launch: `launches=`.
    launches: Vec<Handle>,
    /// The running sub-agents its hidden calls send to, in handle order:
    /// `target=`.
    targets: Vec<Handle>,
    /// The read's flags and those that show its messages.
    recipe_flags: ContentVisibility,
    /// The read's flags alone.
    read_flags: ContentVisibility,
    /// The zone its record shows its times in.
    zone: Zone,
    /// True in a `--match` read when its messages are hidden messages that
    /// match.
    matched: bool,
    /// The read continuing from the run when a budget leaves it out, in a
    /// sliced read.
    slice_continuation: Option<SliceContinuation>,
}

/// The handle of `subagent`; `None` for the session's own messages.
fn subagent_handle(subagent: &Option<SubagentTag>) -> Option<Handle> {
    subagent.as_ref().map(|tag| tag.handle)
}

/// One message's share of a [`HiddenRun`].
struct HiddenMessage<'a> {
    message: &'a AgentMessage,
    hidden: HiddenParts<'a>,
    /// [`HiddenRun::matched`] for the message alone.
    matched: bool,
    /// The flags that show it, or, when a `--match` read matched it,
    /// [`flags_showing_hidden_match`], so its run's recipe shows the match.
    flags: ContentVisibility,
    /// The calls in other messages its hidden results answer.
    answered: Vec<CallAddress>,
    subagent: Option<SubagentTag>,
    /// The sub-agents its hidden calls launch.
    launches: Vec<Handle>,
    /// The running sub-agents its hidden calls send to.
    targets: Vec<Handle>,
}

impl<'a> HiddenRun<'a> {
    fn new(
        conversation: ReadConversation<'a>,
        visibility: ContentVisibility,
        zone: Zone,
        first: HiddenMessage<'a>,
    ) -> Self {
        let mut run = Self {
            conversation,
            messages: MessageRuns::default(),
            hidden: HiddenParts::default(),
            times: None,
            answered: Vec::new(),
            subagent: first.subagent.clone(),
            launches: Vec::new(),
            targets: Vec::new(),
            recipe_flags: visibility,
            read_flags: visibility,
            zone,
            matched: first.matched,
            slice_continuation: None,
        };
        run.push(first);
        run
    }

    /// The ordinal of its first message.
    fn first(&self) -> usize {
        self.messages.first().expect("a run contains a message")
    }

    /// The ordinal of its last message.
    fn last(&self) -> usize {
        self.messages.last().expect("a run contains a message")
    }

    /// True when `next` follows the run's last message, has the run's
    /// owner, and matches exactly when the run's messages match.
    fn continues_with(&self, next: &HiddenMessage<'_>) -> bool {
        self.last() + 1 == next.message.ordinal
            && subagent_handle(&self.subagent) == subagent_handle(&next.subagent)
            && self.matched == next.matched
    }

    fn push(&mut self, next: HiddenMessage<'a>) {
        let ordinal = next.message.ordinal;
        self.messages.push(ordinal, ordinal);
        self.recipe_flags.merge(next.flags);
        self.hidden.add(&next.hidden);
        self.times = [self.times, TimeSpan::of_message(next.message)]
            .into_iter()
            .flatten()
            .reduce(TimeSpan::union);
        self.answered.extend(next.answered);
        self.launches.extend(next.launches);
        self.targets.extend(next.targets);
    }

    /// The run ends here: the calls its results answer from inside it are
    /// not named.
    fn finished(mut self) -> Self {
        self.answered
            .retain(|call| !self.messages.contains(call.ordinal));
        self.answered.sort();
        self.answered.dedup();
        self.targets.sort_unstable();
        self.targets.dedup();
        self
    }

    fn write(&self, writer: &mut RecordWriter<'_>) {
        writer.write_hidden_record(&HiddenRecord {
            first: self.first(),
            last: self.last(),
            time: self.times,
            launches: &self.launches,
            targets: &self.targets,
            count_atoms: self.hidden.count_atoms(),
            answered: &self.answered,
        });
    }
}

/// The `agent read` header. `cut=`, `over-budget=`, `tz=` and the `hidden-`
/// atoms depend on the entries the budget selects, and `full=` is set once
/// they are selected; the other atoms are fixed when the header is made.
struct ReadHeader {
    budget: Option<usize>,
    /// The budget printing every entry whole: `full=` on a header whose
    /// `cut=` is not `none`.
    full: Option<usize>,
    policy: String,
    /// ` last=m409`, or empty when no ref's range was shortened.
    last: String,
    /// ` messages-in-window=N`, or empty without a window.
    window: String,
    /// [`MatchedMessages::atoms`] on a `--match` read, or empty.
    matched: String,
    /// ` hit-outside=m9` for a `--hit` outside the read's messages, or
    /// empty.
    hit_outside: String,
    /// ` warnings=N warning-records=M`, or empty without warning records.
    warnings: String,
}

impl ReadHeader {
    fn new(
        options: ProtocolOptions,
        requests: &[ReadRequest<'_>],
        messages_in_window: ThreadCounts,
        matched_messages: Option<MatchedMessages>,
        priority: &ReadPriority,
        warning_count: usize,
        warning_records: &[String],
    ) -> Self {
        Self {
            budget: options.budget,
            full: None,
            policy: options.visibility().atom(),
            last: last_atom(requests),
            window: window_atom(options.window, messages_in_window),
            matched: matched_messages
                .map(MatchedMessages::atoms)
                .unwrap_or_default(),
            hit_outside: match priority {
                ReadPriority::OutsideHit(hit) => format!(" hit-outside={}", escape_atom(hit)),
                _ => String::new(),
            },
            warnings: warning_atoms(warning_count, warning_records),
        }
    }

    fn line(
        &self,
        cut: &str,
        over_budget: &str,
        offset: FixedOffset,
        hidden_atoms: &str,
    ) -> String {
        format!(
            "protocol agent-read cut={} chars={}{} policy={}{} over-budget={over_budget}{}{}{}{}{hidden_atoms}{}\n",
            escape_atom(cut),
            budget_atom(self.budget),
            full_atom(cut, self.full),
            self.policy,
            self.last,
            self.matched,
            self.hit_outside,
            tz_atom(offset),
            self.window,
            self.warnings
        )
    }

    /// The fixed atoms: the header a budget estimate counts beyond `cut=`,
    /// `chars=`, `full=`, `over-budget=` and the `hidden-` atoms. Every
    /// offset is as long as the offset of `written_at`.
    fn fixed_atoms(&self, written_at: DateTime<Zone>) -> String {
        format!(
            " policy={}{}{}{}{}{}{}",
            self.policy,
            self.last,
            self.matched,
            self.hit_outside,
            tz_atom(output_offset(None, written_at)),
            self.window,
            self.warnings
        )
    }
}

/// ` last=m409`, or ` last=m409,s3:m16` for several refs: for each request
/// whose range ended past its thread's last message, that last message.
/// Empty when no range did.
fn last_atom(requests: &[ReadRequest<'_>]) -> String {
    let last = requests
        .iter()
        .filter_map(|request| request.shortened_to)
        .map(|last| last.to_string())
        .collect::<Vec<_>>();
    if last.is_empty() {
        String::new()
    } else {
        format!(" last={}", last.join(","))
    }
}

#[cfg(test)]
pub fn format_read(
    requests: &[ReadRequest<'_>],
    hit: Option<ProtocolHit>,
    slice: Option<&ReadSlice>,
    options: ProtocolOptions,
) -> Result<String> {
    let priority = hit.map_or(ReadPriority::Start, ReadPriority::Hit);
    format_read_with_warnings(
        requests,
        priority,
        slice,
        options,
        &[],
        crate::agent::test_support::written_at(),
    )
}

/// The read of `requests`, its times in `written_at`'s zone. The `tz=` of a
/// read that does not show a time names the offset of its first session's
/// first time, or of `written_at` in a session without times. A `--match`
/// read without a matched message, of a text containing `|` and a non-empty
/// part, adds a `literal-pipe` warning to the `warnings` it is passed.
pub fn format_read_with_warnings(
    requests: &[ReadRequest<'_>],
    priority: ReadPriority,
    slice: Option<&ReadSlice>,
    options: ProtocolOptions,
    warnings: &[AgentWarning],
    written_at: DateTime<Zone>,
) -> Result<String> {
    let zone = written_at.timezone();
    let one_message_ordinal = named_message_ordinal(requests);
    let mut header_options = options;
    let mut entries = Vec::new();
    let mut request_entry_counts = Vec::with_capacity(requests.len());
    // The entries of the calls of a read of calls with `-B`, `-A` or `-C`,
    // and of their results.
    let mut calls_entries = BTreeSet::new();
    let mut messages_in_window = ThreadCounts::default();
    // The parts hidden in the messages a `--match` read searched and doesn't
    // show.
    let mut unshown_hidden = HiddenParts::default();
    let indexes = requests
        .iter()
        .map(|request| TranscriptIndex::of(request.transcript))
        .collect::<Vec<_>>();
    // A `--match` read slices each message it selects, and shows those with
    // a matching line alone.
    let searches_each_message = matches!(slice, Some(ReadSlice::Match { .. }));
    for (request, index) in requests.iter().zip(&indexes) {
        let request_options = request.options(options);
        header_options = header_options.showing(request_options.visibility());
        let mut selected = requested_messages(request, index)?;
        if let Some(ReadSlice::Lines(_)) = slice {
            // `--lines` slices the named message alone.
            selected.retain(|message| Some(message.ordinal) == one_message_ordinal);
        }
        messages_in_window =
            messages_in_window.add(ThreadCounts::of(in_window(&selected, options.window)));
        let (request, selected) = tail_of(
            request,
            selected,
            index,
            priority.tail(),
            request_options,
            zone,
        )?;
        let shape = ReadShape {
            options: MessageOptions::of(&request, options),
            one_message_ordinal,
            slice,
            searches_each_message,
            zone,
        };
        let mut request_entries = read_entries(&request, selected, index, &shape)?;
        match slice {
            Some(ReadSlice::Match { texts, context }) => {
                request_entries =
                    matched_entries(request_entries, texts, *context, &mut unshown_hidden);
            }
            Some(ReadSlice::Lines(range)) => {
                for entry in request_entries.iter_mut() {
                    if let ReadEntry::Hidden(run) = entry {
                        run.slice_continuation = Some(SliceContinuation {
                            atoms: format!(" lines={range}"),
                            messages: run.messages.clone(),
                        });
                    }
                }
            }
            None => {}
        }
        if let Some(addressed) = shape.options.addressed {
            calls_entries.extend(
                request_entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| {
                        matches!(entry, ReadEntry::Message { rendered, .. }
                            if addressed.are_read_in(rendered.message, &index.links))
                    })
                    .map(|(position, _)| entries.len() + position),
            );
        }
        request_entry_counts.push(request_entries.len());
        entries.extend(request_entries);
    }
    let matched_messages = searches_each_message.then(|| {
        entries
            .iter()
            .map(ReadEntry::matched_messages)
            .fold(MatchedMessages::default(), MatchedMessages::add)
    });
    let literal_pipe = match (slice, matched_messages) {
        (Some(ReadSlice::Match { texts, .. }), Some(matched)) if matched.is_empty() => {
            literal_pipe_warning(texts)
        }
        _ => None,
    };
    let warnings = warnings
        .iter()
        .cloned()
        .chain(literal_pipe)
        .collect::<Vec<_>>();
    let (warning_count, warning_records) = format_warning_records(&warnings);
    let mut header = ReadHeader::new(
        header_options,
        requests,
        messages_in_window,
        matched_messages,
        &priority,
        warning_count,
        &warning_records,
    );
    let (hit, kept_end) = match priority {
        ReadPriority::Start | ReadPriority::OutsideHit(_) => (None, KeptEnd::Start),
        ReadPriority::Hit(hit) => (Some(hit), KeptEnd::Start),
        ReadPriority::Tail(_) => (
            None,
            KeptEnd::RequestEnds(TailOrder::new(&request_entry_counts)),
        ),
    };

    let budget = budget_beside_warnings(options.budget, &warning_records);
    // A budget keeps the units of a hit, or of the calls and their results,
    // then the units before and after them while they fit. A call's unit
    // contains the `hidden` records of the sub-agent messages after it; the
    // other entries between a call and its result are context the budget can
    // leave out.
    let units = BudgetUnits::of(&entries, &request_entry_counts);
    let kept_first = match (hit, &kept_end) {
        (Some(hit), _) => Some(hit_indices(&entries, &hit)),
        (None, KeptEnd::Start) if !calls_entries.is_empty() => Some(calls_entries),
        (None, _) => None,
    }
    .map(|kept| units.whole_units(&kept));
    let protected = kept_first.clone().unwrap_or_default();
    let header_atoms = header.fixed_atoms(written_at);
    let fixed_parts = ReadFixedParts {
        header_atoms: &header_atoms,
        warning_chars: warning_chars(&warning_records),
    };
    let BudgetSelection {
        mut selected,
        truncated,
        full,
    } = kept_end.select(&entries, &units, kept_first, budget, fixed_parts);
    header.full = full;
    let spans = entries.iter().map(EntrySpan::of).collect::<Vec<_>>();
    let offset_without_times = OnceCell::new();
    let render = |entries: &[ReadEntry<'_>], selected: &[usize], cut: &str, size| {
        let mut writer = RecordWriter::new(size, zone);
        if entries.is_empty() && searches_each_message {
            for (request, index) in requests.iter().zip(&indexes) {
                writer.enter_conversation(request.resolved, &index.addresses, &[]);
            }
        }
        write_entries(&mut writer, entries, selected);
        let selected_set = selected.iter().copied().collect::<BTreeSet<_>>();
        let mut hidden = hidden_in(entries, selected.iter().copied());
        hidden.add(&unshown_hidden);
        let hidden_atoms = hidden.total_atoms();
        let offset = writer.header_offset().unwrap_or_else(|| {
            *offset_without_times.get_or_init(|| {
                let session = requests.first().map(|request| &request.transcript.messages);
                output_offset(session.and_then(TimeSpan::of_messages), written_at)
            })
        });
        let mut output = header.line(
            cut,
            &over_budget_ranges(&spans, &selected_set),
            offset,
            &hidden_atoms,
        );
        output.push_str(&writer.into_output());
        for record in continuation_records(&spans, &selected_set) {
            output.push_str(&record);
        }
        output
    };

    // Fit the bodies under a `cut=` that includes `body`, then render with the
    // `cut=` the shown bodies need: dropping `body` from `cut=` shortens the
    // header.
    let fit_and_render =
        |entries: &mut [ReadEntry<'_>], selected: &[usize], truncatable: &BTreeSet<usize>| {
            if let Some(budget) = budget {
                let cut = read_cut(entries.len(), selected, !truncatable.is_empty());
                fit_bodies(entries, selected, truncatable, budget, &render, &cut);
            }
            let cut = read_cut(
                entries.len(),
                selected,
                any_body_truncated(entries, selected),
            );
            render(entries, selected, &cut, RecordSize::Shortened)
        };
    let mut output = fit_and_render(&mut entries, &selected, &truncated);
    if let Some(budget) = budget
        && output.chars().count() > budget
    {
        if !protected.is_empty() {
            selected.retain(|index| protected.contains(index));
        }
        let all_selected = |selected: &[usize]| selected.iter().copied().collect::<BTreeSet<_>>();
        output = fit_and_render(&mut entries, &selected, &all_selected(&selected));
        while output.chars().count() > budget && !selected.is_empty() {
            let Some(omitted) = kept_end.next_to_omit(&selected, &protected, &units) else {
                break;
            };
            // Stop before omitting the last unit: the command reports
            // `budget-too-small` with a budget that fits it. A page without an
            // entry would continue with the whole read.
            if omitted.len() == selected.len() {
                break;
            }
            selected.retain(|entry| !omitted.contains(entry));
            output = fit_and_render(&mut entries, &selected, &all_selected(&selected));
        }
        if output.chars().count() > budget {
            return Ok(cut_short(&output, budget));
        }
    }
    output.push_str(&warning_records.concat());
    Ok(output)
}

#[cfg(test)]
pub fn format_outline(
    resolved: &ResolvedConversation,
    transcript: &AgentTranscript,
    options: ProtocolOptions,
) -> String {
    let request = ReadRequest {
        resolved,
        transcript,
        range: None,
        subagent: None,
        call: None,
        shortened_to: None,
        context_around_calls: None,
    };
    format_outline_with_warnings(
        &request,
        None,
        options,
        &[],
        crate::agent::test_support::written_at(),
    )
    .expect("an outline of a whole session")
}

/// The segments of `request`'s outline with every part shown, at
/// `segment_size` messages each, also in a session too short for segments:
/// each segment's address and the addresses of the messages it covers.
#[cfg(test)]
pub(crate) fn outline_segments(
    request: &ReadRequest<'_>,
    segment_size: usize,
) -> Vec<(String, Vec<String>)> {
    let index = TranscriptIndex::of(request.transcript);
    let options = MessageOptions::of(request, crate::agent::test_support::EVERY_PART);
    let requested = requested_messages(request, &index).unwrap();
    let messages = OutlineMessages::new(
        request,
        requested,
        &index,
        &options,
        crate::agent::test_support::written_at(),
    );
    messages
        .segment_records(segment_size)
        .into_iter()
        .map(|record| {
            let address = record
                .line
                .strip_prefix("seg ")
                .and_then(|line| line.split(' ').next())
                .unwrap()
                .to_owned();
            let covered = record
                .covers
                .map(|position| messages.addresses.message(messages.ordinal(position)))
                .collect();
            (address, covered)
        })
        .collect()
}

/// The outline of the messages `request` names: a range, a sub-agent's
/// alone, or the whole session, its times in `written_at`'s zone; with
/// `tail`, the messages a read of them with `--tail` and `options` reads.
/// The `tz=` of an outline that does not show a time names the offset of
/// the session's first time, or of `written_at` in a session without times.
/// The header's `hidden-` atoms count what `options` hide in those
/// messages, as an unbudgeted read with them counts it. When `options` hide
/// every message, the outline prints [`HiddenRecords`], cut short past its
/// budget.
pub fn format_outline_with_warnings(
    request: &ReadRequest<'_>,
    tail: Option<NonZeroUsize>,
    options: ProtocolOptions,
    warnings: &[AgentWarning],
    written_at: DateTime<Zone>,
) -> Result<String> {
    let (resolved, transcript) = (request.resolved, request.transcript);
    let index = TranscriptIndex::of(transcript);
    let requested = requested_messages(request, &index)?;
    // Count `messages-in-window=` before the tail, as a read counts it.
    let in_window_atom = window_atom(
        options.window,
        ThreadCounts::of(in_window(&requested, options.window)),
    );
    let (request, requested) = tail_of(
        request,
        requested,
        &index,
        tail,
        request.options(options),
        written_at.timezone(),
    )?;
    let request = &request;
    let message_options = MessageOptions::of(request, options);
    let mut hidden = HiddenParts::default();
    for message in in_window(&requested, options.window)
        .filter(|message| message_options.addressed.is_some() || request.call_in(message).is_none())
    {
        hidden.add(&hidden_parts_beside_calls(
            message,
            message_options.of_message(message, &index.links),
            &index.links,
        ));
    }
    let hidden_atoms = hidden.total_atoms();
    let messages = OutlineMessages::new(
        request,
        requested.clone(),
        &index,
        &message_options,
        written_at,
    );
    let options = request.options(options);
    let hidden_records = if messages.len() == 0 {
        read_hidden_records(request, requested, &index, message_options, messages.zone)?
    } else {
        None
    };
    let offset = hidden_records
        .as_ref()
        .and_then(|records| records.offset)
        .unwrap_or(messages.header_offset);
    let header_fields = format!(
        "policy={}{}{}{}{}{in_window_atom}{hidden_atoms}",
        options.visibility().atom(),
        last_atom(std::slice::from_ref(request)),
        session_count_atoms(
            ThreadCounts::of(&transcript.messages),
            index.subagents.count()
        ),
        time_atoms(
            TimeSpan::of_messages(&transcript.messages),
            offset,
            messages.zone
        ),
        tz_atom(offset),
    );
    let (warning_count, warning_records) = format_warning_records(warnings);
    let warning_suffix = warning_atoms(warning_count, &warning_records);
    let chars = budget_atom(options.budget);
    if let Some(records) = hidden_records {
        let output = format!(
            "protocol agent-outline cut=none chars={chars} {header_fields}{warning_suffix}\n{}{}",
            records.text,
            warning_records.concat()
        );
        return Ok(match options.budget {
            Some(budget) if output.chars().count() > budget => cut_short(&output, budget),
            _ => output,
        });
    }
    let conversation = conversation_record(resolved);
    let render_with_chars = |chars: &str, records: &[OutlineRecord]| {
        let mut output = format!(
            "protocol agent-outline cut=none chars={chars} {header_fields}{warning_suffix}\n{conversation}"
        );
        output.push_str(&messages.legend_records(records));
        output.push_str(&outline_records_text(records, offset));
        for record in &warning_records {
            output.push_str(record);
        }
        output
    };
    let render = |records: &[OutlineRecord]| render_with_chars(&chars, records);

    let Some(budget) = options.budget else {
        return Ok(render(&messages.records(OUTLINE_MIN_SEGMENT_SIZE)));
    };
    Ok(
        fitted_outline(&messages, budget, render).unwrap_or_else(|| {
            let coarsest = messages.records(messages.coarsest_segment_size());
            let chars_beside_budget =
                |records: &[OutlineRecord]| render_with_chars("", records).chars().count();
            // `fitted_outline` tries the smallest segments only when the
            // coarsest fit.
            let full = smallest_budget_fitting(
                chars_beside_budget(&messages.records(OUTLINE_MIN_SEGMENT_SIZE))
                    .max(chars_beside_budget(&coarsest)),
            );
            let header_fields = OutlineHeaderFields {
                fields: &header_fields,
                offset,
                full,
            };
            truncated_outline(
                &messages,
                &coarsest,
                budget,
                header_fields,
                (warning_count, &warning_records),
            )
        }),
    )
}

/// The records `agent read` of `request` with `options` prints below its
/// header when it shows none of the `requested` messages, and the offset of
/// their first `day` record.
struct HiddenRecords {
    /// The `conversation` record, then the legend, `day` and `hidden`
    /// records and the `read` record showing them.
    text: String,
    offset: Option<FixedOffset>,
}

/// The [`HiddenRecords`] of the read of `request`, whose `requested`
/// messages `options` all hide, its times in `zone`; `None` when they don't
/// hide a part.
fn read_hidden_records<'a>(
    request: &ReadRequest<'a>,
    requested: Vec<&'a AgentMessage>,
    index: &'a TranscriptIndex<'a>,
    options: MessageOptions,
    zone: Zone,
) -> Result<Option<HiddenRecords>> {
    let shape = ReadShape {
        options,
        one_message_ordinal: None,
        slice: None,
        searches_each_message: false,
        zone,
    };
    let entries = read_entries(request, requested, index, &shape)?;
    if entries.is_empty() {
        return Ok(None);
    }
    let mut writer = RecordWriter::new(RecordSize::Shortened, zone);
    write_entries(
        &mut writer,
        &entries,
        &(0..entries.len()).collect::<Vec<_>>(),
    );
    Ok(Some(HiddenRecords {
        offset: writer.header_offset(),
        text: writer.into_output(),
    }))
}

/// The fixed atoms of an outline's header, the offset its `tz=` names, and
/// its `full=`: the smallest budget printing the outline `--no-budget`
/// prints.
#[derive(Clone, Copy)]
struct OutlineHeaderFields<'f> {
    fields: &'f str,
    offset: FixedOffset,
    full: usize,
}

/// `records`, with the `day` record before each message record on another
/// day, below a header whose `tz=` names `offset`.
fn outline_records_text(records: &[OutlineRecord], offset: FixedOffset) -> String {
    let mut text = String::new();
    let mut days = DayRecords::below_header(Some(offset));
    for record in records {
        if let Some(day) = record.day.and_then(|day| days.record_before(day)) {
            text.push_str(&day);
        }
        text.push_str(&record.line);
    }
    text
}

/// The outline at the smallest segment size, from `OUTLINE_MIN_SEGMENT_SIZE`
/// up, that fits `budget`. `None` when one segment holding every visible
/// message does not fit, or, when [`OutlineMessages::records`] prints the
/// same records at every size, when those records do not fit.
fn fitted_outline(
    messages: &OutlineMessages<'_>,
    budget: usize,
    render: impl Fn(&[OutlineRecord]) -> String,
) -> Option<String> {
    let fits = |size| render(&messages.records(size)).chars().count() <= budget;
    let coarsest = messages.coarsest_segment_size();
    if !fits(coarsest) {
        return None;
    }
    let size = (OUTLINE_MIN_SEGMENT_SIZE..=coarsest).find(|&size| fits(size))?;
    Some(render(&messages.records(size)))
}

/// The leading `records` that fit `budget` under a `cut=tail` header, a
/// `continue read` record for the omitted messages, then every warning
/// record, whole: `warnings` holds their count and the records.
fn truncated_outline(
    messages: &OutlineMessages<'_>,
    records: &[OutlineRecord],
    budget: usize,
    header: OutlineHeaderFields<'_>,
    warnings: (usize, &[String]),
) -> String {
    let (warning_count, warning_records) = warnings;
    let conversation = conversation_record(messages.resolved);
    let OutlineHeaderFields {
        fields: header_fields,
        full,
        ..
    } = header;
    let warning_record_count = warning_records.len();
    let keeping = |keep: usize| {
        let over_budget_records = records.len() - keep;
        let mut truncated = format!(
            "protocol agent-outline cut=tail chars={budget}{} {header_fields} over-budget-records={over_budget_records} warnings={warning_count} warning-records={warning_record_count}\n",
            full_atom("tail", Some(full))
        );
        truncated.push_str(&conversation);
        truncated.push_str(&messages.legend_records(&records[..keep]));
        truncated.push_str(&outline_records_text(&records[..keep], header.offset));
        if let Some(first_omitted) = records.get(keep) {
            truncated.push_str(&messages.continue_read_record(first_omitted.covers.start));
        }
        truncated.push_str(&warning_records.concat());
        truncated
    };
    (0..=records.len())
        .rev()
        .map(keeping)
        .find(|truncated| truncated.chars().count() <= budget)
        .unwrap_or_else(|| cut_short(&keeping(0), budget))
}

/// One line of an outline, the indices of the visible messages it covers,
/// the handles of the sub-agents whose messages it covers, and, for a
/// message's record, the day its time falls on.
struct OutlineRecord {
    line: String,
    covers: Range<usize>,
    subagents: Vec<Handle>,
    day: Option<Day>,
}

/// The messages an outline shows. A segment's character count and times are
/// found in constant time, and each message's snippet is made on first use,
/// because choosing a segment size renders an outline per candidate size.
struct OutlineMessages<'a> {
    resolved: &'a ResolvedConversation,
    /// The addresses the outline prints for the conversation's messages.
    addresses: &'a MessageAddresses,
    /// The messages the outline's ref names, shown or not: a range, a
    /// sub-agent's launch, messages and reports, or the whole session.
    requested: MessageRuns,
    visible: Vec<RenderedMessage<'a>>,
    /// The message ordinal and calls of a call's address with `-B`, `-A` or
    /// `-C`; `None` for another outline.
    addressed_calls: Option<(usize, CallRange)>,
    /// True at the index of each visible message a read of
    /// `addressed_calls` prints: the record of the calls, and of each
    /// message containing their results.
    is_read_by_addressed_calls: Vec<bool>,
    /// The characters of the visible messages before each index.
    chars_before: Vec<usize>,
    times: RangeSpans,
    snippets: Vec<OnceCell<String>>,
    /// Each run of consecutive visible messages of one sub-agent, in order.
    subagent_runs: Vec<SubagentRun>,
    /// The sub-agent of each handle a visible message carries.
    subagents: HashMap<Handle, SubagentTag>,
    /// The index of each visible message a segment may start at, then the
    /// count of visible messages: in an outline of the session's own
    /// messages each group's first, as a segment holds whole groups; in a
    /// sub-agent's outline each message of another thread than the one
    /// before it, as a segment holds one thread's messages.
    segment_starts: Vec<usize>,
    /// True for an outline of the session's own messages; false for a
    /// sub-agent's.
    of_own_messages: bool,
    /// True for an outline of a call's address: it prints the record of each
    /// call, of each result and of each message `-B`, `-A` and `-C` add,
    /// whatever their count.
    of_addressed_calls: bool,
    /// The offset the header's `tz=` names: that of the outline's first time
    /// and of its first `day` record, or of the session's first time when
    /// the outline doesn't show a time.
    header_offset: FixedOffset,
    /// The zone the outline shows its times in.
    zone: Zone,
    /// The flags the outline shows a message with outside a call's address
    /// and its results.
    visibility: ContentVisibility,
}

/// Consecutive visible messages of one sub-agent: their indices among the
/// visible messages, and its handle.
struct SubagentRun {
    indices: Range<usize>,
    handle: Handle,
}

impl<'a> OutlineMessages<'a> {
    /// The `requested` messages of `request` that `options` show, each
    /// named as `index` names it, their times in `written_at`'s zone.
    /// `written_at` sets the header offset in a session without times.
    fn new(
        request: &ReadRequest<'a>,
        requested: Vec<&'a AgentMessage>,
        index: &'a TranscriptIndex<'a>,
        options: &MessageOptions,
        written_at: DateTime<Zone>,
    ) -> Self {
        let zone = written_at.timezone();
        let resolved = request.resolved;
        let mut requested_runs = MessageRuns::default();
        for message in &requested {
            requested_runs.push(message.ordinal, message.ordinal);
        }
        let render = |message, call_lines| {
            let mut rendered = shown_message_beside_calls(
                resolved,
                message,
                index,
                options.of_message(message, &index.links),
                call_lines,
                zone,
            )?;
            rendered.name_subagents(&index.subagents);
            Some(rendered)
        };
        let addressed = options.addressed;
        let (visible, is_read_by_addressed_calls): (Vec<_>, Vec<_>) = requested
            .into_iter()
            .flat_map(|message| {
                let Some(calls) = request.call_in(message) else {
                    let is_result = addressed
                        .is_some_and(|addressed| addressed.are_answered_in(message, &index.links));
                    return render(message, CallLines::Collapsed)
                        .map(|rendered| (rendered, is_result))
                        .into_iter()
                        .collect();
                };
                // With `-B`, `-A` or `-C`, the calls' message prints its own
                // record before theirs.
                let rest = addressed
                    .and_then(|_| render(message, CallLines::Collapsed)?.without_calls(calls));
                let alone = render(message, CallLines::Whole).map(|mut rendered| {
                    rendered.keep_calls_alone(calls);
                    rendered
                });
                rest.map(|rendered| (rendered, false))
                    .into_iter()
                    .chain(alone.map(|rendered| (rendered, addressed.is_some())))
                    .collect::<Vec<_>>()
            })
            .unzip();
        let chars_before = std::iter::once(0)
            .chain(visible.iter().scan(0, |total, message| {
                *total += message.content.text.chars().count();
                Some(*total)
            }))
            .collect();
        let mut subagent_runs: Vec<SubagentRun> = Vec::new();
        let mut subagents = HashMap::new();
        for (position, tag) in visible
            .iter()
            .enumerate()
            .filter_map(|(position, message)| Some((position, message.subagent.as_ref()?)))
        {
            match subagent_runs.last_mut() {
                Some(run) if run.handle == tag.handle && run.indices.end == position => {
                    run.indices.end += 1;
                }
                _ => subagent_runs.push(SubagentRun {
                    indices: position..position + 1,
                    handle: tag.handle,
                }),
            }
            subagents.insert(tag.handle, tag.clone());
        }
        let of_own_messages = request.subagent.is_none();
        let mut segment_starts = Vec::new();
        let mut last_start_key = None;
        for (position, rendered) in visible.iter().enumerate() {
            let start_key = if of_own_messages {
                Some(index.addresses.group_of(rendered.message.ordinal))
            } else {
                rendered.subagent.as_ref().map(|tag| tag.handle)
            };
            if position == 0 || last_start_key != Some(start_key) {
                segment_starts.push(position);
                last_start_key = Some(start_key);
            }
        }
        segment_starts.push(visible.len());
        Self {
            resolved,
            addresses: &index.addresses,
            segment_starts,
            of_own_messages,
            of_addressed_calls: request.call.is_some(),
            requested: requested_runs,
            chars_before,
            times: RangeSpans::new(visible.iter().map(|message| message.times).collect()),
            snippets: visible.iter().map(|_| OnceCell::new()).collect(),
            subagent_runs,
            subagents,
            header_offset: output_offset(
                visible
                    .iter()
                    .find_map(|message| message.times)
                    .or_else(|| TimeSpan::of_messages(&request.transcript.messages)),
                written_at,
            ),
            zone,
            visible,
            addressed_calls: addressed.map(|addressed| (addressed.ordinal, addressed.calls)),
            is_read_by_addressed_calls,
            visibility: options.base.visibility(),
        }
    }

    /// The `continue read` record of the requested messages from the visible
    /// message at `first` on, with the outline's flags. The ref of the
    /// addressed calls replaces the omitted records of the calls and of
    /// their results.
    fn continue_read_record(&self, first: usize) -> String {
        let omitted = self
            .requested
            .between(self.ordinal(first), self.ordinal(self.len() - 1));
        let mut read_by_calls = BTreeSet::new();
        let mut read_by_runs = BTreeSet::new();
        for (message, &is_read_by_calls) in self.visible[first..]
            .iter()
            .zip(&self.is_read_by_addressed_calls[first..])
        {
            let ordinals = if is_read_by_calls {
                &mut read_by_calls
            } else {
                &mut read_by_runs
            };
            ordinals.insert(message.message.ordinal);
        }
        let reference = self.resolved.reference.canonical();
        let refs = match self.addressed_calls {
            Some((ordinal, calls)) if !read_by_calls.is_empty() => {
                let replaced = read_by_calls.difference(&read_by_runs).copied().collect();
                omitted
                    .without(&self.with_hidden_subagent_messages_of_groups(&omitted, replaced))
                    .refs_beside_calls(&reference, self.addresses, ordinal, calls)
            }
            _ => omitted.refs(&reference, self.addresses),
        };
        continue_read_record(&refs, "", self.visibility)
    }

    /// `replaced`, and, when the outline hides sub-agent messages, the
    /// sub-agent messages of `omitted` in the groups of the session's own
    /// messages in `replaced`. The outline doesn't print a record of them,
    /// and a ref naming them without their own message would show them.
    fn with_hidden_subagent_messages_of_groups(
        &self,
        omitted: &MessageRuns,
        replaced: BTreeSet<usize>,
    ) -> BTreeSet<usize> {
        if self.visibility.subagents {
            return replaced;
        }
        let in_replaced_groups = omitted
            .ordinals()
            .filter(|&ordinal| {
                self.addresses
                    .own_message_of_group(ordinal)
                    .is_some_and(|own| own != ordinal && replaced.contains(&own))
            })
            .collect::<Vec<_>>();
        replaced.into_iter().chain(in_replaced_groups).collect()
    }

    /// The legend record of each sub-agent whose messages `records` cover,
    /// in handle order.
    fn legend_records(&self, records: &[OutlineRecord]) -> String {
        records
            .iter()
            .flat_map(|record| record.subagents.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|handle| self.subagents[&handle].legend())
            .collect()
    }

    /// The handles of the sub-agents whose messages the visible messages at
    /// `covers` hold, in handle order.
    fn subagents_in(&self, covers: Range<usize>) -> Vec<Handle> {
        let first = self
            .subagent_runs
            .partition_point(|run| run.indices.end <= covers.start);
        let mut handles = self.subagent_runs[first..]
            .iter()
            .take_while(|run| run.indices.start < covers.end)
            .map(|run| run.handle)
            .collect::<Vec<_>>();
        handles.sort_unstable();
        handles.dedup();
        handles
    }

    fn len(&self) -> usize {
        self.visible.len()
    }

    /// The segment size that puts every visible message in one segment. A
    /// session of 20 or fewer visible messages has one record per message at
    /// any size.
    fn coarsest_segment_size(&self) -> usize {
        self.len().max(OUTLINE_MIN_SEGMENT_SIZE)
    }

    fn ordinal(&self, index: usize) -> usize {
        self.visible[index].message.ordinal
    }

    fn chars(&self, range: Range<usize>) -> usize {
        self.chars_before[range.end] - self.chars_before[range.start]
    }

    fn snippet(&self, index: usize) -> &str {
        self.snippets[index].get_or_init(|| snippet(&self.visible[index].content.text))
    }

    /// One record per message in a short session, or per call, result and
    /// message in an outline of a call's address; otherwise one per `segment_size`
    /// messages. An outline of the session's own messages ends each segment
    /// at a group's end: a segment contains whole groups, at most
    /// `segment_size` messages, or one group longer than that.
    fn records(&self, segment_size: usize) -> Vec<OutlineRecord> {
        let count = self.len();
        if count <= OUTLINE_SHORT_MESSAGE_LIMIT || self.of_addressed_calls {
            return (0..count)
                .flat_map(|index| self.message_records(index))
                .collect();
        }
        self.segment_records(segment_size)
    }

    /// One record per `segment_size` messages, as [`Self::records`] ends each.
    fn segment_records(&self, segment_size: usize) -> Vec<OutlineRecord> {
        let count = self.len();
        let mut records = Vec::new();
        let mut start = 0;
        while start < count {
            let end = self.segment_end(start, segment_size);
            records.push(self.segment_record(start..end));
            start = end;
        }
        records
    }

    /// The index after the last visible message of the segment from `start`:
    /// `segment_size` messages on, moved back to the last group's end before
    /// it, or on to the end of the group holding `start` when that group
    /// alone is longer. A sub-agent's outline ends the segment earlier where
    /// the thread changes.
    fn segment_end(&self, start: usize, segment_size: usize) -> usize {
        let limit = self.len().min(start + segment_size);
        let starts = &self.segment_starts;
        let next_start = starts[starts.partition_point(|&position| position <= start)];
        if !self.of_own_messages {
            return limit.min(next_start);
        }
        let before_limit = starts[starts.partition_point(|&group| group <= limit) - 1];
        if before_limit > start {
            before_limit
        } else {
            next_start
        }
    }

    /// The records of the visible message at `index`: its own record, or
    /// for a message showing the calls of a call's address, the record of
    /// each call and of each result it contains of them.
    fn message_records(&self, index: usize) -> Vec<OutlineRecord> {
        let rendered = &self.visible[index];
        if !rendered.shows_addressed_calls {
            return vec![self.message_record(index)];
        }
        let content = &rendered.content;
        content
            .blocks
            .iter()
            .filter_map(|block| {
                let (start, time) = match block.owner {
                    BlockOwner::Call(call) => {
                        let call = &content.calls[call];
                        let time = call.time.map(|span| RecordTime::of(span, self.zone));
                        let field = time.map(RecordTime::field).unwrap_or_default();
                        let record = call.record(rendered.subagent.as_ref());
                        (call_record_start(&record, self.addresses, &field), time)
                    }
                    BlockOwner::Result(result) => {
                        let result = &content.results[result];
                        let time = result.time.map(|span| RecordTime::of(span, self.zone));
                        let field = time.map(RecordTime::field).unwrap_or_default();
                        let start = call_result_record_start(
                            &result.record(),
                            self.addresses,
                            &field,
                            false,
                        );
                        (start, time)
                    }
                    BlockOwner::Message => return None,
                };
                Some(OutlineRecord {
                    line: format!(
                        "{start} chars={} | {}\n",
                        block.chars,
                        snippet(&content.block_text(block))
                    ),
                    covers: index..index + 1,
                    subagents: rendered.subagent.iter().map(|tag| tag.handle).collect(),
                    day: time.map(RecordTime::day),
                })
            })
            .collect()
    }

    /// `m12 user 14:30:12 chars=340 | snippet`. An outline does not print
    /// the records of calls a read collapses: a result names the tool of each
    /// call it answers.
    fn message_record(&self, index: usize) -> OutlineRecord {
        let rendered = &self.visible[index];
        let time = rendered.times.map(|span| RecordTime::of(span, self.zone));
        let record = MessageRecord {
            ordinal: rendered.message.ordinal,
            subagent: rendered.subagent.as_ref(),
            source_word: rendered.source_word(),
            time: rendered.times,
            from: rendered.from,
            answered: &rendered.answered,
            trailing_atoms: String::new(),
        };
        let start = message_record_start(
            &record,
            self.addresses,
            &time.map(RecordTime::field).unwrap_or_default(),
            true,
        );
        OutlineRecord {
            line: format!(
                "{start} chars={} | {}\n",
                self.chars(index..index + 1),
                self.snippet(index)
            ),
            covers: index..index + 1,
            subagents: rendered.subagent.iter().map(|tag| tag.handle).collect(),
            day: time.map(RecordTime::day),
        }
    }

    /// `seg m1..m20 s3,s4 chars=… | first snippet / last snippet`, with the
    /// handles of the sub-agents whose messages it covers.
    fn segment_record(&self, covers: Range<usize>) -> OutlineRecord {
        let (first, last) = (covers.start, covers.end - 1);
        let subagents = self.subagents_in(covers.clone());
        let (first_ordinal, last_ordinal) = (self.ordinal(first), self.ordinal(last));
        let address = if self.of_own_messages {
            self.addresses.groups(first_ordinal, last_ordinal)
        } else {
            self.addresses.range(first_ordinal, last_ordinal)
        };
        OutlineRecord {
            line: format!(
                "seg {address}{} chars={}{} | {} / {}\n",
                handles_field(&subagents),
                self.chars(covers.clone()),
                time_atoms(self.times.of(covers.clone()), self.header_offset, self.zone),
                self.snippet(first),
                self.snippet(last)
            ),
            covers,
            subagents,
            day: None,
        }
    }
}

fn is_in_window(message: &AgentMessage, window: TimeFilter) -> bool {
    window.contains_message(TimeSpan::of_message(message))
}

fn in_window<'a, 's>(
    messages: &'s [&'a AgentMessage],
    window: TimeFilter,
) -> impl Iterator<Item = &'a AgentMessage> + 's {
    messages
        .iter()
        .copied()
        .filter(move |message| is_in_window(message, window))
}

/// A count of messages: the session's own, and its sub-agents'.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ThreadCounts {
    pub own: usize,
    pub subagents: usize,
}

impl ThreadCounts {
    pub fn of<'m>(messages: impl IntoIterator<Item = &'m AgentMessage>) -> Self {
        let mut counts = Self::default();
        for message in messages {
            if message.subagent.is_some() {
                counts.subagents += 1;
            } else {
                counts.own += 1;
            }
        }
        counts
    }

    fn add(self, other: Self) -> Self {
        Self {
            own: self.own + other.own,
            subagents: self.subagents + other.subagents,
        }
    }

    /// ` messages=30 subagent-messages=18` for `name` `messages`; the second
    /// atom is left out at 0.
    pub fn atoms(self, name: &str) -> String {
        let mut atoms = format!(" {name}={}", self.own);
        if self.subagents > 0 {
            atoms.push_str(&format!(" subagent-{name}={}", self.subagents));
        }
        atoms
    }
}

/// ` messages=409 subagents=7 subagent-messages=215`: a session's own
/// messages, its sub-agent handles and their messages; the last two are left
/// out at 0.
pub fn session_count_atoms(messages: ThreadCounts, subagents: usize) -> String {
    let mut atoms = format!(" messages={}", messages.own);
    if subagents > 0 {
        atoms.push_str(&format!(" subagents={subagents}"));
    }
    if messages.subagents > 0 {
        atoms.push_str(&format!(" subagent-messages={}", messages.subagents));
    }
    atoms
}

/// ` messages-in-window=N subagent-messages-in-window=M` for a window with
/// bounds; empty without one.
fn window_atom(window: TimeFilter, messages_in_window: ThreadCounts) -> String {
    if window.is_active() {
        messages_in_window.atoms("messages-in-window")
    } else {
        String::new()
    }
}

/// The first `budget` characters of `output`, an output longer than
/// `budget`, without a line break at their end: an output cut short never
/// ends on a whole record, and the command reports `budget-too-small` rather
/// than an output missing its last records and warnings.
pub(crate) fn cut_short(output: &str, budget: usize) -> String {
    let mut cut = output.chars().take(budget).collect::<String>();
    if cut.ends_with('\n') {
        cut.pop();
    }
    cut
}

pub fn escape_atom(value: &str) -> String {
    let mut escaped = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'.'
            | b'_'
            | b'~'
            | b':'
            | b'/'
            | b'+'
            | b'-' => escaped.push(byte as char),
            _ => escaped.push_str(&format!("%{byte:02X}")),
        }
    }
    escaped
}

pub(crate) fn protocol_snippet(text: &str, limit: usize) -> String {
    let sanitized = sanitize_agent_text(text);
    let normalized = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= limit {
        normalized
    } else {
        let mut snippet = normalized
            .chars()
            .take(limit.saturating_sub(3))
            .collect::<String>();
        snippet.push_str("...");
        snippet
    }
}

pub(crate) fn title_for_conversation(conversation: &crate::history::Conversation) -> String {
    conversation
        .custom_title
        .as_deref()
        .or(conversation.summary.as_deref())
        .unwrap_or(&conversation.preview)
        .to_string()
}

/// The messages `request` names: a call's and its results' with the
/// messages of its context, a sub-agent's launch, messages and reports, a
/// sub-agent's messages in its range, its range, or the whole transcript.
fn requested_messages<'a>(
    request: &ReadRequest<'a>,
    index: &TranscriptIndex<'_>,
) -> Result<Vec<&'a AgentMessage>> {
    if request.call.is_some() {
        let mut messages = requested_call_messages(request, index)?;
        messages.extend(messages_around_calls(request, index, &messages)?);
        messages.sort_by_key(|message| message.ordinal);
        messages.dedup_by_key(|message| message.ordinal);
        return Ok(messages);
    }
    match (request.subagent, request.range) {
        (Some(handle), None) => subagent_messages(request.transcript, &index.subagents, handle),
        (Some(handle), Some(range)) => Ok(selected_messages(request.transcript, Some(range))
            .into_iter()
            .filter(|message| index.subagents.handle_of(message.ordinal) == Some(handle))
            .collect()),
        (None, range) => Ok(selected_messages(request.transcript, range)),
    }
}

/// The ordinals of the messages `request` names, as a read selects them,
/// whatever its flags show.
pub fn requested_ordinals(request: &ReadRequest<'_>) -> Result<BTreeSet<usize>> {
    ordinals_of(request, &TranscriptIndex::of(request.transcript))
}

/// A `--tail` of the messages a read with every part shows inside `window`,
/// its times in `zone`. The zone doesn't change which messages show.
#[derive(Clone, Copy, Debug)]
pub struct Tail {
    pub count: NonZeroUsize,
    pub window: TimeFilter,
    pub zone: Zone,
}

/// [`requested_ordinals`] of `request`, or of a read of it with `tail`, and
/// for a read of calls, the parts of their message it names.
pub fn requested_ordinals_and_called_parts(
    request: &ReadRequest<'_>,
    tail: Option<Tail>,
) -> Result<(BTreeSet<usize>, Option<CalledParts>)> {
    let index = TranscriptIndex::of(request.transcript);
    let requested = requested_messages(request, &index)?;
    let (request, requested) = match tail {
        Some(Tail {
            count,
            window,
            zone,
        }) => tail_of(
            request,
            requested,
            &index,
            Some(count),
            ProtocolOptions::every_part(window),
            zone,
        )?,
        None => (request.clone(), requested),
    };
    Ok((
        requested.iter().map(|message| message.ordinal).collect(),
        called_parts(&request, &index.links),
    ))
}

fn ordinals_of(request: &ReadRequest<'_>, index: &TranscriptIndex<'_>) -> Result<BTreeSet<usize>> {
    Ok(requested_messages(request, index)?
        .into_iter()
        .map(|message| message.ordinal)
        .collect())
}

/// The parts of message `ordinal` that a call's address names: its calls,
/// and the results the message contains of them, by their indices in its
/// parts.
#[derive(Clone, Debug)]
pub struct CalledParts {
    pub ordinal: usize,
    pub parts: BTreeSet<usize>,
}

impl CalledParts {
    /// The parts of `message`, message `ordinal`, at the indices `parts`
    /// names.
    pub fn parts_of<'m>(
        &'m self,
        message: &'m AgentMessage,
    ) -> impl Iterator<Item = &'m AgentMessagePart> {
        message
            .parts
            .iter()
            .enumerate()
            .filter(|(index, _)| self.parts.contains(index))
            .map(|(_, part)| part)
    }
}

/// The parts of the message containing the calls `request` reads alone:
/// those calls, and the results the message contains of them. `None` for a
/// request without calls.
fn called_parts(request: &ReadRequest<'_>, links: &CallLinks<'_>) -> Option<CalledParts> {
    let calls = request.call?;
    let ordinal = request.called_message()?;
    let message = request
        .transcript
        .messages
        .iter()
        .find(|message| message.ordinal == ordinal)?;
    let call_indices = message
        .parts
        .iter()
        .enumerate()
        .filter(|(_, part)| matches!(part, AgentMessagePart::ToolUse { .. }))
        .map(|(index, _)| index);
    let addressed_calls = call_indices
        .zip(numbered_calls(message))
        .filter(|(_, (number, _))| calls.contains(*number))
        .map(|(index, _)| index);
    let addressed_results = message
        .parts
        .iter()
        .enumerate()
        .filter(|(_, part)| match part {
            AgentMessagePart::ToolResult { tool_use_id, .. } => links
                .call_in_own_message(message, tool_use_id)
                .is_some_and(|call| calls.contains(call.address.number)),
            _ => false,
        })
        .map(|(index, _)| index);
    Some(CalledParts {
        ordinal,
        parts: addressed_calls.chain(addressed_results).collect(),
    })
}

/// The `invalid-ref` error of `--lines` on `request`, a read of calls:
/// `--lines` slices one message. The error names a read of the calls'
/// message with `--tools`, and with `--tool-results` when that message
/// contains a result of them, and a read of the other messages containing
/// their results with `--tool-results`. `None` for a request without
/// calls.
pub fn lines_on_calls_error(request: &ReadRequest<'_>) -> Result<Option<AgentError>> {
    let Some(calls) = request.call else {
        return Ok(None);
    };
    let index = TranscriptIndex::of(request.transcript);
    let call_messages = requested_call_messages(request, &index)?;
    let Some(called) = called_parts(request, &index.links) else {
        return Ok(None);
    };
    let called_message = request
        .transcript
        .messages
        .iter()
        .find(|message| message.ordinal == called.ordinal)
        .expect("the calls' message is among the messages the read names");
    let result_in_called_message = called
        .parts_of(called_message)
        .any(|part| matches!(part, AgentMessagePart::ToolResult { .. }));
    let result_messages = call_messages
        .iter()
        .map(|message| message.ordinal)
        .filter(|&ordinal| ordinal != called.ordinal)
        .collect::<Vec<_>>();
    let reference = request.resolved.reference.canonical();
    let read_of = |ordinal| format!("{reference}:{}", index.addresses.message(ordinal));
    let one_call = calls.first == calls.last;
    let (the_calls, owner) = if one_call {
        ("the call", "its")
    } else {
        ("the calls", "their")
    };
    let results = if one_call && result_messages.len() + usize::from(result_in_called_message) == 1
    {
        "result"
    } else {
        "results"
    };
    let mut detail = format!(
        "--lines slices one message; use {} --tools",
        read_of(called.ordinal)
    );
    if result_in_called_message {
        detail.push_str(&format!(
            " --tool-results for {the_calls} and {owner} {results}"
        ));
    } else {
        detail.push_str(&format!(" for {the_calls}"));
    }
    if !result_messages.is_empty() {
        let reads = result_messages
            .into_iter()
            .map(read_of)
            .collect::<Vec<_>>()
            .join(",");
        detail.push_str(&format!(" or {reads} --tool-results for {owner} {results}"));
    }
    Ok(Some(AgentError::invalid_ref("command", detail)))
}

/// Message `ordinal`, containing `calls`, and the messages containing their
/// results. A call the message doesn't contain is `out-of-range`.
fn call_messages<'a>(
    transcript: &'a AgentTranscript,
    index: &TranscriptIndex<'_>,
    ordinal: usize,
    calls: CallRange,
) -> Result<Vec<&'a AgentMessage>> {
    let addresses = &index.addresses;
    let message = selected_messages(transcript, Some(MessageRange::single(ordinal)))
        .into_iter()
        .next()
        .ok_or_else(|| {
            AgentError::out_of_range(
                None,
                format!(
                    "message {} is not in the transcript",
                    addresses.message(ordinal)
                ),
            )
        })?;
    let numbered = numbered_calls(message).collect::<Vec<_>>();
    let mut results = Vec::new();
    for number in calls.numbers() {
        let call = number.checked_sub(1).and_then(|index| numbered.get(index));
        let Some((_, AgentMessagePart::ToolUse { id, .. })) = call else {
            return Err(AgentError::out_of_range(
                None,
                format!(
                    "call {} exceeds message {}'s {} calls",
                    addresses.call(CallAddress { ordinal, number }),
                    addresses.message(ordinal),
                    numbered.len()
                ),
            )
            .into());
        };
        results.extend(index.links.results_of(message, id));
    }
    Ok(transcript
        .messages
        .iter()
        .filter(|candidate| candidate.ordinal == ordinal || results.contains(&candidate.ordinal))
        .collect())
}

/// The calls `request` reads alone: their message and the messages
/// containing their results, without the messages of their context.
fn requested_call_messages<'a>(
    request: &ReadRequest<'a>,
    index: &TranscriptIndex<'_>,
) -> Result<Vec<&'a AgentMessage>> {
    let Some(calls) = request.call else {
        return Ok(Vec::new());
    };
    let ordinal = request.called_message().ok_or_else(|| {
        AgentError::out_of_range(None, "the call's message is not in the transcript")
    })?;
    call_messages(request.transcript, index, ordinal, calls)
}

/// The messages of the calls' thread that `request.context_around_calls`
/// covers around `called`, the messages a read of the calls prints: the
/// counted messages before the calls' message, the messages to the last of
/// `called` in that thread, and the counted messages after it. Empty
/// without a context.
fn messages_around_calls<'a>(
    request: &ReadRequest<'a>,
    index: &TranscriptIndex<'_>,
    called: &[&AgentMessage],
) -> Result<Vec<&'a AgentMessage>> {
    let (Some(context), Some(ordinal)) = (request.context_around_calls, request.called_message())
    else {
        return Ok(Vec::new());
    };
    let addresses = &index.addresses;
    let call = addresses.address(ordinal);
    let last = called
        .iter()
        .map(|message| addresses.address(message.ordinal))
        .filter(|address| address.thread == call.thread)
        .map(|address| address.first)
        .max()
        .unwrap_or(call.first);
    let covered = context.around(ThreadRange::closed(call.thread, call.first, last));
    let resolved = addresses.resolve(covered)?;
    Ok(selected_messages(request.transcript, Some(resolved.range))
        .into_iter()
        .filter(|message| {
            resolved.subagent.is_none()
                || index.subagents.handle_of(message.ordinal) == resolved.subagent
        })
        .collect())
}

/// The messages of `transcript` in `range`, a resolved ref's, or every
/// message.
fn selected_messages(
    transcript: &AgentTranscript,
    range: Option<MessageRange>,
) -> Vec<&AgentMessage> {
    let Some(range) = range else {
        return transcript.messages.iter().collect();
    };
    transcript
        .messages
        .iter()
        .filter(|message| range.start <= message.ordinal && message.ordinal <= range.end)
        .collect()
}

/// The messages a read of sub-agent `handle` alone shows: its launch, its
/// messages and its reports. A handle the transcript does not hold is a
/// `not-found` error.
fn subagent_messages<'a>(
    transcript: &'a AgentTranscript,
    subagents: &Subagents,
    handle: Handle,
) -> Result<Vec<&'a AgentMessage>> {
    let ordinals = subagents
        .messages_read_with(handle)
        .ok_or_else(|| AgentError::unknown_subagent(handle))?;
    Ok(transcript
        .messages
        .iter()
        .filter(|message| ordinals.binary_search(&message.ordinal).is_ok())
        .collect())
}

/// The request a read of `request` with `options` and `--tail` `tail`
/// reads, and its messages among `request`'s `selected`; `request` and
/// `selected` themselves without a tail. A tail counts a call and its
/// results as one: on a range of calls, it reads the range's last calls.
fn tail_of<'a>(
    request: &ReadRequest<'a>,
    selected: Vec<&'a AgentMessage>,
    index: &'a TranscriptIndex<'a>,
    tail: Option<NonZeroUsize>,
    options: ProtocolOptions,
    zone: Zone,
) -> Result<(ReadRequest<'a>, Vec<&'a AgentMessage>)> {
    let Some(count) = tail else {
        return Ok((request.clone(), selected));
    };
    let Some(calls) = request.call else {
        let tail = tail_messages(request, selected, index, count, options, zone);
        return Ok((request.clone(), tail));
    };
    let last_calls = ReadRequest {
        call: Some(calls.last_calls(count.get())),
        ..request.clone()
    };
    let selected = requested_messages(&last_calls, index)?;
    Ok((last_calls, selected))
}

/// `selected` from its `count`th-last message `options` show of the counted
/// thread onwards; all of `selected` when fewer than `count` of them show. A
/// read of a sub-agent counts its messages, any other read the session's
/// own.
fn tail_messages<'a>(
    request: &ReadRequest<'a>,
    mut selected: Vec<&'a AgentMessage>,
    index: &'a TranscriptIndex<'a>,
    count: NonZeroUsize,
    options: ProtocolOptions,
    zone: Zone,
) -> Vec<&'a AgentMessage> {
    let start = selected
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| index.subagents.handle_of(message.ordinal) == request.subagent)
        .filter(|(_, message)| {
            shown_message(
                request.resolved,
                message,
                index,
                options,
                CallLines::Collapsed,
                zone,
            )
            .is_some()
        })
        .nth(count.get() - 1)
        .map_or(0, |(index, _)| index);
    selected.split_off(start)
}

/// The parts that the entries at `indices` hide.
fn hidden_in<'a>(
    entries: &[ReadEntry<'a>],
    indices: impl IntoIterator<Item = usize>,
) -> HiddenParts<'a> {
    let mut hidden = HiddenParts::default();
    for index in indices {
        hidden.add(entries[index].hidden());
    }
    hidden
}

/// The ordinal of the message a read of one message names: `REF:m7`, or a
/// ref with `--anchor`.
fn named_message_ordinal(requests: &[ReadRequest<'_>]) -> Option<usize> {
    match requests {
        [request] => request.named_message().map(|message| message.ordinal),
        _ => None,
    }
}

/// The entries of `entries` with a match, [`ReadEntry::has_match`], each
/// continued by `--match` with `context` through the entries up to the next
/// of them. The parts the others hide are added to `unshown_hidden`.
fn matched_entries<'a>(
    entries: Vec<ReadEntry<'a>>,
    texts: &[String],
    context: MatchContext,
    unshown_hidden: &mut HiddenParts<'a>,
) -> Vec<ReadEntry<'a>> {
    let mut matched: Vec<ReadEntry<'a>> = Vec::new();
    for mut entry in entries {
        if !entry.has_match() {
            unshown_hidden.add(entry.hidden());
            if let Some(continuation) = matched
                .last_mut()
                .and_then(|previous| previous.slice_continuation_mut().as_mut())
            {
                continuation.read_through(&entry.messages());
            }
            continue;
        }
        *entry.slice_continuation_mut() = Some(SliceContinuation {
            atoms: format!(" {}", match_atoms(texts, context)),
            messages: entry.messages(),
        });
        matched.push(entry);
    }
    matched
}

/// The `continue read` recipe of an entry a budget leaves out of a sliced
/// read. In a `--match` read, it reads from a matched entry through the
/// messages up to the next matched one, with the read's `--match`.
#[derive(Clone, Debug)]
struct SliceContinuation {
    /// The slice's atoms: ` match=B9 context=3`,
    /// ` match=B9 match=B12 context=3` or ` lines=4..9`.
    atoms: String,
    /// The messages the recipe reads.
    messages: MessageRuns,
}

impl SliceContinuation {
    /// Read `messages` too, and the messages between the recipe's last
    /// message and the first of them.
    fn read_through(&mut self, messages: &MessageRuns) {
        if let (Some(last), Some(first)) = (self.messages.last(), messages.first())
            && last + 1 < first
        {
            self.messages.push(last + 1, first - 1);
        }
        self.messages.extend(messages);
    }
}

/// The messages a `--match` read matched.
#[derive(Clone, Copy, Debug, Default)]
struct MatchedMessages {
    /// The messages it shows with a matching line.
    shown: usize,
    /// The hidden messages that match, and the shown messages whose only
    /// match is in a hidden part.
    hidden: usize,
}

impl MatchedMessages {
    fn add(self, other: Self) -> Self {
        Self {
            shown: self.shown + other.shown,
            hidden: self.hidden + other.hidden,
        }
    }

    fn is_empty(self) -> bool {
        self.shown + self.hidden == 0
    }

    /// ` matched-messages=2 hidden-matched-messages=8`; the second atom is
    /// left out at 0.
    fn atoms(self) -> String {
        let mut atoms = format!(" matched-messages={}", self.shown);
        if self.hidden > 0 {
            atoms.push_str(&format!(" hidden-matched-messages={}", self.hidden));
        }
        atoms
    }
}

/// The options a read renders each message with.
struct ReadShape<'s> {
    options: MessageOptions,
    /// The ordinal of the message a one-message read names: its calls show
    /// whole, and its record carries `anchor=`.
    one_message_ordinal: Option<usize>,
    slice: Option<&'s ReadSlice>,
    /// True for a `--match` read: it shows each message with a matching
    /// line as a read of it alone shows it.
    searches_each_message: bool,
    /// The zone the read shows its times in.
    zone: Zone,
}

impl ReadShape<'_> {
    /// True when the read shows message `ordinal` as a read of it alone
    /// shows it: its calls whole and its record carrying `anchor=`.
    fn shows_as_alone(&self, ordinal: usize) -> bool {
        self.one_message_ordinal == Some(ordinal) || self.searches_each_message
    }
}

/// The options a request's messages show with. A read of calls with `-B`,
/// `-A` or `-C` shows the calls' message by the read's flags beside the
/// calls, the messages containing their results as a read of the calls
/// does, and the other messages by the read's flags.
#[derive(Clone, Copy, Debug)]
struct MessageOptions {
    /// [`ReadRequest::context_options`] for a read of calls with `-B`, `-A`
    /// or `-C`; [`ReadRequest::options`] for any other read.
    base: ProtocolOptions,
    addressed: Option<AddressedCalls>,
}

impl MessageOptions {
    fn of(request: &ReadRequest<'_>, options: ProtocolOptions) -> Self {
        let addressed = request
            .context_around_calls
            .and(request.call)
            .zip(request.called_message())
            .map(|(calls, ordinal)| AddressedCalls {
                ordinal,
                calls,
                result_options: request.options(options),
            });
        Self {
            base: match addressed {
                Some(_) => request.context_options(options),
                None => request.options(options),
            },
            addressed,
        }
    }

    /// The options `message` shows with: a message containing a result of
    /// the addressed calls shows as a read of the calls shows it.
    fn of_message(self, message: &AgentMessage, links: &CallLinks<'_>) -> Self {
        match self.addressed {
            Some(addressed) if addressed.are_answered_in(message, links) => Self {
                base: addressed.result_options,
                addressed: None,
            },
            _ => self,
        }
    }
}

/// The calls of a call's address, in message `ordinal`, that a read with
/// `-B`, `-A` or `-C` shows whole, with their results, whatever its flags.
#[derive(Clone, Copy, Debug)]
struct AddressedCalls {
    ordinal: usize,
    calls: CallRange,
    /// [`ReadRequest::options`]: the options of a message containing their
    /// results, as a read of the calls shows it.
    result_options: ProtocolOptions,
}

impl AddressedCalls {
    /// True for the calls' message and for each message containing a result
    /// of one of them: the messages a read of the calls prints.
    fn are_read_in(&self, message: &AgentMessage, links: &CallLinks<'_>) -> bool {
        message.ordinal == self.ordinal || self.are_answered_in(message, links)
    }

    /// True when `message` contains a result of one of the calls and isn't
    /// the calls' message.
    fn are_answered_in(&self, message: &AgentMessage, links: &CallLinks<'_>) -> bool {
        message.ordinal != self.ordinal
            && message.parts.iter().any(|part| {
                matches!(part, AgentMessagePart::ToolResult { .. })
                    && self.contain(message, part, links)
            })
    }

    fn names(&self, call: CallAddress) -> bool {
        call.ordinal == self.ordinal && self.calls.contains(call.number)
    }

    /// True when `part` of `message` is one of the calls or a result of one.
    fn contain(
        &self,
        message: &AgentMessage,
        part: &AgentMessagePart,
        links: &CallLinks<'_>,
    ) -> bool {
        match part {
            AgentMessagePart::ToolUse { .. } => numbered_calls(message).any(|(number, call)| {
                std::ptr::eq(call, part)
                    && self.names(CallAddress {
                        ordinal: message.ordinal,
                        number,
                    })
            }),
            AgentMessagePart::ToolResult { tool_use_id, .. } => {
                links
                    .call_in_own_message(message, tool_use_id)
                    .is_some_and(|call| self.names(call.address))
                    || links
                        .call_of(message, tool_use_id)
                        .is_some_and(|call| call.parts.iter().any(|&part| self.names(part)))
            }
            AgentMessagePart::Text { .. } | AgentMessagePart::Thinking { .. } => false,
        }
    }
}

/// The calls, results, sub-agents and message addresses a read looks up
/// across a whole transcript.
struct TranscriptIndex<'a> {
    links: CallLinks<'a>,
    subagents: Subagents,
    addresses: MessageAddresses,
}

impl<'a> TranscriptIndex<'a> {
    fn of(transcript: &'a AgentTranscript) -> Self {
        let links = CallLinks::of(transcript);
        let handles = SubagentHandles::of(transcript);
        let addresses = MessageAddresses::of(transcript, &handles);
        Self {
            subagents: Subagents::of(transcript, &links, &handles, &addresses),
            links,
            addresses,
        }
    }
}

/// Each message of `request` inside the window that shows text, and a
/// [`HiddenRun`] for each run of those that do not, when the run hides a
/// part. A message outside the window, a gap in `messages`, or a message of
/// another owner ends the run. When the read hides sub-agent messages, the
/// sub-agent messages after one of the session's own messages form one run
/// per sub-agent: [`HiddenSubagentRuns`].
fn read_entries<'a>(
    request: &ReadRequest<'a>,
    messages: Vec<&'a AgentMessage>,
    index: &'a TranscriptIndex<'a>,
    shape: &ReadShape<'_>,
) -> Result<Vec<ReadEntry<'a>>> {
    let conversation = ReadConversation {
        resolved: request.resolved,
        addresses: &index.addresses,
        subagent: request
            .subagent
            .and_then(|handle| index.subagents.tag(handle)),
        range: request.range,
        calls: request.called_message().zip(request.call),
    };
    let mut entries = Vec::new();
    let mut run: Option<HiddenRun<'a>> = None;
    let mut subagent_runs = HiddenSubagentRuns::default();
    let mut previous_ordinal: Option<usize> = None;
    for message in messages {
        if previous_ordinal.is_none_or(|previous| previous + 1 != message.ordinal) {
            finish_hidden_runs(&mut entries, &mut run, &mut subagent_runs);
        }
        previous_ordinal = Some(message.ordinal);
        let message_options = shape.options.of_message(message, &index.links);
        let options = message_options.base;
        if !is_in_window(message, options.window) {
            finish_hidden_runs(&mut entries, &mut run, &mut subagent_runs);
            continue;
        }
        let hidden = hidden_parts_beside_calls(message, message_options, &index.links);
        let shown_alone = shape
            .shows_as_alone(message.ordinal)
            .then_some(message.ordinal);
        let call_lines = match message_options.addressed {
            Some(_) => CallLines::Collapsed,
            None => request.call_lines(message, shown_alone),
        };
        match shown_message_beside_calls(
            request.resolved,
            message,
            index,
            message_options,
            call_lines,
            shape.zone,
        ) {
            Some(mut rendered) => {
                finish_hidden_runs(&mut entries, &mut run, &mut subagent_runs);
                rendered.conversation = conversation;
                let calls = request.call_in(message);
                if shown_alone.is_some() && calls.is_none() {
                    rendered.anchor =
                        Some(request.transcript.message_anchor(request.resolved, message));
                }
                rendered.name_subagents(&index.subagents);
                let calls_alone = calls.filter(|_| shape.options.addressed.is_none());
                if let Some(calls) = calls_alone {
                    rendered.keep_calls_alone(calls);
                } else if calls.is_some()
                    && let Some(read_alone) = shown_message(
                        request.resolved,
                        message,
                        index,
                        options.showing(rendered.visibility),
                        CallLines::Whole,
                        shape.zone,
                    )
                {
                    rendered.content.numbering = rendered.content.numbered_in(&read_alone.content);
                }
                let mut rendered = apply_read_slice(rendered, shape.slice)?;
                if rendered.matched_lines == Some(0)
                    && calls_alone.is_none()
                    && let Some(flags) =
                        flags_showing_hidden_part_match(request, message, index, shape)
                {
                    rendered.keep_record_of_hidden_match(flags);
                }
                let hidden = if calls_alone.is_some() {
                    HiddenParts::default()
                } else {
                    rendered.keep_own_record_with_atoms(&hidden);
                    hidden
                };
                entries.push(ReadEntry::Message {
                    rendered: Box::new(rendered),
                    hidden,
                });
            }
            None => {
                let call_addresses = || {
                    numbered_calls(message).map(|(number, _)| CallAddress {
                        ordinal: message.ordinal,
                        number,
                    })
                };
                check_lines_of_hidden_message(request, message, index, shape)?;
                let match_flags = flags_showing_hidden_match(request, message, index, shape);
                let next = HiddenMessage {
                    message,
                    matched: match_flags.is_some(),
                    flags: match_flags.unwrap_or_else(|| flags_showing(message)),
                    hidden,
                    answered: calls_answered_by_hidden_results(message, &index.links, options),
                    subagent: index.subagents.tag_of(message.ordinal),
                    launches: call_addresses()
                        .filter_map(|address| index.subagents.launched_by(address))
                        .collect(),
                    targets: call_addresses()
                        .filter_map(|address| index.subagents.targeted_by(address))
                        .collect(),
                };
                let start_run =
                    |next| HiddenRun::new(conversation, options.visibility(), shape.zone, next);
                if next.subagent.is_some() && !options.visibility().subagents {
                    entries.extend(hidden_run_entry(run.take()));
                    subagent_runs.push(next, start_run);
                    continue;
                }
                subagent_runs.finish_into(&mut entries);
                match run.as_mut() {
                    Some(current) if current.continues_with(&next) => current.push(next),
                    _ => {
                        entries.extend(hidden_run_entry(run.take()));
                        run = Some(start_run(next));
                    }
                }
            }
        }
    }
    finish_hidden_runs(&mut entries, &mut run, &mut subagent_runs);
    Ok(entries)
}

/// Move the pending runs, as entries, to the end of `entries`: the session's
/// `run`, then `subagent_runs`.
fn finish_hidden_runs<'a>(
    entries: &mut Vec<ReadEntry<'a>>,
    run: &mut Option<HiddenRun<'a>>,
    subagent_runs: &mut HiddenSubagentRuns<'a>,
) {
    entries.extend(hidden_run_entry(run.take()));
    subagent_runs.finish_into(entries);
}

/// The runs of hidden sub-agent messages after one of the session's own
/// messages, in a read hiding sub-agent messages: one run per sub-agent, in
/// the order of the sub-agents' first messages there. Parallel sub-agents'
/// messages interleave; a record per switch between them could fill the
/// budget. In a `--match` read, a sub-agent's messages start a new run where
/// they change between matching and not matching, so each run's messages
/// stay consecutive in its sub-agent's thread.
#[derive(Default)]
struct HiddenSubagentRuns<'a>(Vec<HiddenRun<'a>>);

impl<'a> HiddenSubagentRuns<'a> {
    /// Add `next` to its sub-agent's last run when both match or both don't;
    /// otherwise add the run `start` makes of it.
    fn push(
        &mut self,
        next: HiddenMessage<'a>,
        start: impl FnOnce(HiddenMessage<'a>) -> HiddenRun<'a>,
    ) {
        let handle = subagent_handle(&next.subagent);
        match self
            .0
            .iter_mut()
            .rev()
            .find(|run| subagent_handle(&run.subagent) == handle)
        {
            Some(run) if run.matched == next.matched => run.push(next),
            _ => self.0.push(start(next)),
        }
    }

    /// Move the runs, as entries, to the end of `entries`.
    fn finish_into(&mut self, entries: &mut Vec<ReadEntry<'a>>) {
        entries.extend(
            self.0
                .drain(..)
                .filter_map(|run| hidden_run_entry(Some(run))),
        );
    }
}

/// The fewest flags showing a line of `message`, a message the read hides,
/// that the read's `--match` matches: those that show the message, else
/// those showing every part of it. `None` when neither shows such a line.
fn flags_showing_hidden_match<'a>(
    request: &ReadRequest<'a>,
    message: &'a AgentMessage,
    index: &'a TranscriptIndex<'a>,
    shape: &ReadShape<'_>,
) -> Option<ContentVisibility> {
    let Some(ReadSlice::Match { texts, .. }) = shape.slice else {
        return None;
    };
    let shows_match = |flags| shows_match_with(request, message, index, shape, texts, flags);
    let showing_message = flags_showing(message);
    let showing_every_part = flags_showing_every_part(message);
    if shows_match(showing_message) {
        Some(showing_message)
    } else if showing_every_part != showing_message && shows_match(showing_every_part) {
        Some(showing_every_part)
    } else {
        None
    }
}

/// For `message`, a message the read shows without a matching line, each
/// of `--tools`, `--tool-results` and `--thinking` that shows a line the
/// read's `--match` matches. `None` when the three together don't show one.
fn flags_showing_hidden_part_match<'a>(
    request: &ReadRequest<'a>,
    message: &'a AgentMessage,
    index: &'a TranscriptIndex<'a>,
    shape: &ReadShape<'_>,
) -> Option<ContentVisibility> {
    let Some(ReadSlice::Match { texts, .. }) = shape.slice else {
        return None;
    };
    let shows_match = |flags| shows_match_with(request, message, index, shape, texts, flags);
    let tools = ContentVisibility {
        tools: true,
        ..ContentVisibility::default()
    };
    let tool_results = ContentVisibility {
        tool_results: true,
        ..ContentVisibility::default()
    };
    let thinking = ContentVisibility {
        thinking: true,
        ..ContentVisibility::default()
    };
    let mut every_flag = tools;
    every_flag.merge(tool_results);
    every_flag.merge(thinking);
    if !shows_match(every_flag) {
        return None;
    }
    [tools, tool_results, thinking]
        .into_iter()
        .filter(|&flag| shows_match(flag))
        .reduce(|mut flags, flag| {
            flags.merge(flag);
            flags
        })
}

/// True when a read with `flags` added prints a line of `message` that
/// `texts` match.
fn shows_match_with<'a>(
    request: &ReadRequest<'a>,
    message: &'a AgentMessage,
    index: &'a TranscriptIndex<'a>,
    shape: &ReadShape<'_>,
    texts: &[String],
    flags: ContentVisibility,
) -> bool {
    shown_hidden_message(request, message, index, shape, flags).is_some_and(|shown| {
        let lines = shown.content.text.split('\n').collect::<Vec<_>>();
        !matching_lines(&lines, texts).is_empty()
    })
}

/// Fails `out-of-range` when the read's `--lines` slice starts past the
/// last line of `message`, a message the read hides, as a read with the
/// flags that show it prints it: as for a message the read shows.
fn check_lines_of_hidden_message<'a>(
    request: &ReadRequest<'a>,
    message: &'a AgentMessage,
    index: &'a TranscriptIndex<'a>,
    shape: &ReadShape<'_>,
) -> Result<()> {
    let Some(slice @ ReadSlice::Lines(_)) = shape.slice else {
        return Ok(());
    };
    let flags = flags_showing(message);
    if let Some(shown) = shown_hidden_message(request, message, index, shape, flags) {
        apply_read_slice(shown, Some(slice))?;
    }
    Ok(())
}

/// `message`, a message the read hides, as a read with `flags` added prints
/// it, its calls whole.
fn shown_hidden_message<'a>(
    request: &ReadRequest<'a>,
    message: &'a AgentMessage,
    index: &'a TranscriptIndex<'a>,
    shape: &ReadShape<'_>,
    flags: ContentVisibility,
) -> Option<RenderedMessage<'a>> {
    shown_message(
        request.resolved,
        message,
        index,
        shape.options.base.showing(flags),
        CallLines::Whole,
        shape.zone,
    )
}

fn hidden_run_entry(run: Option<HiddenRun<'_>>) -> Option<ReadEntry<'_>> {
    run.filter(|run| !run.hidden.is_empty())
        .map(|run| ReadEntry::Hidden(Box::new(run.finished())))
}

/// The calls in other messages that `message`'s hidden results answer.
fn calls_answered_by_hidden_results(
    message: &AgentMessage,
    links: &CallLinks<'_>,
    options: ProtocolOptions,
) -> Vec<CallAddress> {
    let visibility = options.visibility();
    if !visibility.message_is_visible(message) {
        return Vec::new();
    }
    message
        .parts
        .iter()
        .filter(|part| !visibility.part_is_visible(part) && part_has_text(part))
        .filter_map(|part| match part {
            AgentMessagePart::ToolResult { tool_use_id, .. } => links.call_of(message, tool_use_id),
            _ => None,
        })
        .flat_map(|call| call.parts)
        .collect()
}

/// The parts of `message` that `visibility` hides and that hold text. A
/// sub-agent message that `visibility` hides whole counts as one message.
fn hidden_parts(message: &AgentMessage, visibility: ContentVisibility) -> HiddenParts<'_> {
    hidden_parts_but(message, visibility, |_| false)
}

/// [`hidden_parts`] of `message` with `options`, apart from the calls and
/// results it shows whatever its flags.
fn hidden_parts_beside_calls<'m>(
    message: &'m AgentMessage,
    options: MessageOptions,
    links: &CallLinks<'_>,
) -> HiddenParts<'m> {
    let visibility = options.base.visibility();
    match options.addressed {
        Some(addressed) => hidden_parts_but(message, visibility, |part| {
            addressed.contain(message, part, links)
        }),
        None => hidden_parts(message, visibility),
    }
}

/// [`hidden_parts`], apart from the parts `is_shown` accepts.
fn hidden_parts_but(
    message: &AgentMessage,
    visibility: ContentVisibility,
    is_shown: impl Fn(&AgentMessagePart) -> bool,
) -> HiddenParts<'_> {
    let mut hidden = HiddenParts::default();
    if !visibility.message_is_visible(message) {
        if message.parts.iter().any(part_has_text) {
            hidden.add_subagent_message();
        }
        return hidden;
    }
    for part in &message.parts {
        if !visibility.part_is_visible(part) && part_has_text(part) && !is_shown(part) {
            hidden.add_part(part);
        }
    }
    hidden
}

/// The flags a read needs to show `message`: `--subagents` for a sub-agent's
/// message, and, for a message without text, the flag of each kind of part
/// it holds.
pub(crate) fn flags_showing(message: &AgentMessage) -> ContentVisibility {
    let has_text = message
        .parts
        .iter()
        .any(|part| matches!(part, AgentMessagePart::Text { .. }) && part_has_text(part));
    if has_text {
        ContentVisibility {
            subagents: message.parent_tool_use_id.is_some(),
            ..ContentVisibility::default()
        }
    } else {
        flags_showing_every_part(message)
    }
}

/// The flags a read needs to show every part of `message`: `--subagents`
/// for a sub-agent's message, and the flag of each kind of part with text
/// it holds.
fn flags_showing_every_part(message: &AgentMessage) -> ContentVisibility {
    let mut flags = ContentVisibility {
        subagents: message.parent_tool_use_id.is_some(),
        ..ContentVisibility::default()
    };
    for part in message.parts.iter().filter(|part| part_has_text(part)) {
        match part {
            AgentMessagePart::ToolUse { .. } => flags.tools = true,
            AgentMessagePart::ToolResult { .. } => flags.tool_results = true,
            AgentMessagePart::Thinking { .. } => flags.thinking = true,
            AgentMessagePart::Text { .. } => {}
        }
    }
    flags
}

/// True when `part` holds text. Claude Code records most thinking parts
/// without text; a read neither shows nor counts them.
fn part_has_text(part: &AgentMessagePart) -> bool {
    match part {
        AgentMessagePart::Text { text, .. } => !text.trim().is_empty(),
        AgentMessagePart::ToolUse { .. } => true,
        AgentMessagePart::ToolResult { content, .. } => {
            content.as_ref().is_some_and(read_result_has_text)
        }
        AgentMessagePart::Thinking { thinking, .. } => !thinking.trim().is_empty(),
    }
}

/// `message` of the conversation `resolved` as a read with `options` shows
/// it, its links and addresses from `index`; `None` when it does not show.
fn shown_message<'a>(
    resolved: &'a ResolvedConversation,
    message: &'a AgentMessage,
    index: &'a TranscriptIndex<'a>,
    options: ProtocolOptions,
    call_lines: CallLines,
    zone: Zone,
) -> Option<RenderedMessage<'a>> {
    let options = MessageOptions {
        base: options,
        addressed: None,
    };
    shown_message_beside_calls(resolved, message, index, options, call_lines, zone)
}

/// [`shown_message`] with `options`: its calls that `options.addressed`
/// names show whole, and they and their results show whatever the flags.
fn shown_message_beside_calls<'a>(
    resolved: &'a ResolvedConversation,
    message: &'a AgentMessage,
    index: &'a TranscriptIndex<'a>,
    options: MessageOptions,
    call_lines: CallLines,
    zone: Zone,
) -> Option<RenderedMessage<'a>> {
    if !is_in_window(message, options.base.window) {
        return None;
    }
    let conversation = ReadConversation {
        resolved,
        addresses: &index.addresses,
        subagent: None,
        range: None,
        calls: None,
    };
    render_message(
        conversation,
        message,
        &index.links,
        options,
        call_lines,
        zone,
    )
}

fn render_message<'a>(
    conversation: ReadConversation<'a>,
    message: &'a AgentMessage,
    links: &CallLinks<'a>,
    options: MessageOptions,
    call_lines: CallLines,
    zone: Zone,
) -> Option<RenderedMessage<'a>> {
    let mut visibility = options.base.visibility();
    if !visibility.message_is_visible(message) {
        return None;
    }
    let is_addressed = |part: &AgentMessagePart| {
        options
            .addressed
            .is_some_and(|addressed| addressed.contain(message, part, links))
    };
    let is_shown = |part: &AgentMessagePart| {
        (visibility.part_is_visible(part) || is_addressed(part)) && part_has_text(part)
    };
    let mut body = Vec::new();
    let mut answered: Vec<AnsweredCall<'a>> = Vec::new();
    let mut results = Vec::new();
    for part in message.parts.iter().filter(|part| is_shown(part)) {
        match part {
            AgentMessagePart::Text { text, .. } => body.push(sanitize_agent_text(text)),
            AgentMessagePart::ToolResult {
                tool_use_id,
                content: Some(content),
                source,
            } => {
                let text = sanitize_agent_text(&read_result_text(content));
                if let Some(call) = links.call_in_own_message(message, tool_use_id) {
                    results.push(ShownResult {
                        call,
                        time: source.timestamp.as_deref().and_then(TimeSpan::of_timestamp),
                        text,
                    });
                    continue;
                }
                if !text.trim().is_empty() {
                    answered.extend(links.call_of(message, tool_use_id));
                }
                body.push(text);
            }
            AgentMessagePart::Thinking { thinking, .. } => {
                body.push(format!("thinking: {}", sanitize_agent_text(thinking)));
            }
            AgentMessagePart::ToolUse { .. }
            | AgentMessagePart::ToolResult { content: None, .. } => {}
        }
    }
    let calls = numbered_calls(message)
        .filter(|(_, part)| is_shown(part))
        .filter_map(|(number, part)| match part {
            AgentMessagePart::ToolUse {
                id,
                name,
                tool,
                input,
                source,
            } => {
                let call_lines = if is_addressed(part) {
                    CallLines::Whole
                } else {
                    call_lines
                };
                let read = tool_call_read_text(name, *tool, input, call_lines);
                let copy = if read.is_collapsed {
                    CallCopy::Collapsed
                } else {
                    CallCopy::Whole
                };
                Some(ShownCall {
                    address: CallAddress {
                        ordinal: message.ordinal,
                        number,
                    },
                    time: source.timestamp.as_deref().and_then(TimeSpan::of_timestamp),
                    text: read.text,
                    copy,
                    whole_lines: read.whole_lines,
                    name,
                    input,
                    results: links.results_of(message, id),
                    launches: None,
                    target: None,
                })
            }
            _ => None,
        })
        .filter(|call| !call.text.trim().is_empty())
        .collect::<Vec<_>>();
    let body = body
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    results.retain(|result| !result.text.trim().is_empty());
    answered.dedup();
    let numbering = match call_lines {
        CallLines::Whole => LineNumbering::Own,
        CallLines::Collapsed => LineNumbering::CallsCollapsed,
    };
    visibility.merge(ContentVisibility {
        tools: message
            .parts
            .iter()
            .any(|part| matches!(part, AgentMessagePart::ToolUse { .. }) && is_addressed(part)),
        tool_results: message
            .parts
            .iter()
            .any(|part| matches!(part, AgentMessagePart::ToolResult { .. }) && is_addressed(part)),
        ..ContentVisibility::default()
    });
    (!body.is_empty() || !calls.is_empty() || !results.is_empty()).then(|| {
        let content = MessageContent::new(body, calls, results, numbering);
        RenderedMessage {
            conversation,
            message,
            times: TimeSpan::of_message(message),
            has_own_record: content.has_body_block(),
            shows_addressed_calls: false,
            content,
            truncation: None,
            slice: None,
            matched_lines: None,
            hidden_match: None,
            slice_continuation: None,
            anchor: None,
            answered,
            visibility,
            subagent: None,
            from: None,
            zone,
        }
    })
}

/// `rendered` sliced to `slice`. The slice numbers the lines of its content,
/// and each sliced line shows below the record it belongs to; the message's
/// own record, carrying `slice=`, always prints.
fn apply_read_slice<'a>(
    mut rendered: RenderedMessage<'a>,
    slice: Option<&ReadSlice>,
) -> Result<RenderedMessage<'a>> {
    let Some(slice) = slice else {
        return Ok(rendered);
    };
    let lines = rendered.content.text.split('\n').collect::<Vec<_>>();
    let selected: BTreeSet<usize>;
    let mut matches = Vec::new();
    match slice {
        ReadSlice::Lines(range) => {
            if range.start > lines.len() {
                return Err(AgentError::out_of_range(
                    None,
                    format!(
                        "content line range {range} starts after message {}'s last line, {}",
                        rendered
                            .conversation
                            .addresses
                            .message(rendered.message.ordinal),
                        lines.len()
                    ),
                )
                .into());
            }
            let end = range.end.unwrap_or(lines.len()).min(lines.len());
            selected = (range.start..=end).collect();
            rendered.slice = Some(format!("lines={}..{end}", range.start));
        }
        ReadSlice::Match { texts, context } => {
            matches = matching_lines(&lines, texts);
            selected = matches
                .iter()
                .flat_map(|line| {
                    line.saturating_sub(context.before).max(1)
                        ..=line.saturating_add(context.after).min(lines.len())
                })
                .collect();
            rendered.slice = Some(format!(
                "{} matches={}",
                match_atoms(texts, *context),
                matches.len()
            ));
            rendered.matched_lines = Some(matches.len());
        }
    }
    rendered.content = rendered.content.sliced(&selected, &matches);
    rendered.has_own_record = !rendered.shows_addressed_calls;
    Ok(rendered)
}

/// The numbers, from 1, of the `lines` containing one of `texts`, ignoring
/// case.
fn matching_lines(lines: &[&str], texts: &[String]) -> Vec<usize> {
    let texts_lower = texts
        .iter()
        .map(|text| text.to_lowercase())
        .collect::<Vec<_>>();
    lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let line_lower = line.to_lowercase();
            texts_lower
                .iter()
                .any(|text| line_lower.contains(text.as_str()))
                .then_some(index + 1)
        })
        .collect()
}

/// The `literal-pipe` warning of a `--match` read of `texts` without a match,
/// when a text contains `|` and a non-empty part: it names the first text
/// containing `|`, and lists a flag for each non-empty part of such a text,
/// a text without `|` and a text made only of `|` as typed.
fn literal_pipe_warning(texts: &[String]) -> Option<AgentWarning> {
    /// The parts of `text` between `|`, without the spaces around them,
    /// those left empty dropped; none for a text without `|`.
    fn piped_parts(text: &str) -> Vec<&str> {
        if !text.contains('|') {
            return Vec::new();
        }
        text.split('|')
            .map(|part| part.trim_matches(' '))
            .filter(|part| !part.is_empty())
            .collect()
    }
    if texts.iter().all(|text| piped_parts(text).is_empty()) {
        return None;
    }
    let first_piped = texts.iter().find(|text| text.contains('|'))?;
    let flags = texts
        .iter()
        .flat_map(|text| match piped_parts(text) {
            parts if parts.is_empty() => vec![text.as_str()],
            parts => parts,
        })
        .map(|text| {
            if text.contains([' ', '|']) {
                format!("--match \"{text}\"")
            } else {
                format!("--match {text}")
            }
        })
        .collect::<Vec<_>>();
    Some(AgentWarning::literal_pipe(format!(
        "--match searched for the literal text {first_piped}; to match any of several \
         texts, repeat the flag: {}",
        flags.join(" ")
    )))
}

/// `match=B9 match=B12 context=3`: each `--match` text, percent-encoded, and
/// the lines around each match, as a slice record and a `continue read`
/// recipe print them.
fn match_atoms(texts: &[String], context: MatchContext) -> String {
    let atoms = texts
        .iter()
        .map(|text| format!("match={}", escape_atom(text)))
        .collect::<Vec<_>>();
    format!("{}{}", atoms.join(" "), context.atoms())
}

/// The `selected` lines of `lines`, counting from 1, each numbered as
/// `number_of` numbers it and marked `>` when it is one of `matches`, with
/// `...` between runs; and the number each output line shows, `None` for a
/// `...`.
fn numbered_lines(
    lines: &[&str],
    selected: impl IntoIterator<Item = usize>,
    matches: &[usize],
    number_of: impl Fn(usize) -> usize,
) -> (String, Vec<Option<usize>>) {
    let mut output = Vec::new();
    let mut numbers = Vec::new();
    let mut previous = None;
    for line in selected {
        if previous.is_some_and(|previous| line > previous + 1) {
            output.push("...".to_string());
            numbers.push(None);
        }
        let marker = if matches.contains(&line) { ">" } else { " " };
        let number = number_of(line);
        output.push(format!("{marker}{number}: {}", lines[line - 1]));
        numbers.push(Some(number));
        previous = Some(line);
    }
    (output.join("\n"), numbers)
}

fn any_body_truncated(entries: &[ReadEntry<'_>], selected: &[usize]) -> bool {
    selected.iter().any(|&index| {
        matches!(&entries[index], ReadEntry::Message { rendered, .. }
            if rendered.truncation.is_some())
    })
}

/// Truncate the content of the `truncatable` messages so `selected` fits
/// `budget`, every other message whole. When the read fits with each message
/// at its [`TRUNCATION_FLOOR_CHARS`], each keeps them; the rest of the budget
/// is shared among the messages from the shortest up, and a message shorter
/// than its share shows whole. A message's share pays for the `day` records
/// its truncation adds between entries.
fn fit_bodies(
    entries: &mut [ReadEntry<'_>],
    selected: &[usize],
    truncatable: &BTreeSet<usize>,
    budget: usize,
    render: &impl Fn(&[ReadEntry<'_>], &[usize], &str, RecordSize) -> String,
    cut: &str,
) {
    let mut messages = Vec::new();
    for &index in selected {
        if let ReadEntry::Message { rendered, hidden } = &mut entries[index] {
            rendered.truncation = None;
            if truncatable.contains(&index) {
                let whole = rendered.measured_chars(hidden, None);
                let floor = rendered
                    .floor_truncation()
                    .map(|floor| (rendered.measured_chars(hidden, Some(&floor)), floor))
                    .filter(|&(chars, _)| chars < whole);
                let floor_chars = floor.as_ref().map_or(whole, |&(chars, _)| chars);
                rendered.truncation = floor.map(|(_, floor)| floor);
                messages.push((index, whole, floor_chars));
            }
        }
    }
    if messages.is_empty() {
        return;
    }
    let rendered_chars = |entries: &[ReadEntry<'_>]| {
        render(entries, selected, cut, RecordSize::Full)
            .chars()
            .count()
    };
    // Measure the read with each message at its floor, not emptied: a floor
    // holding a date change prints the `day` record the next entry would
    // otherwise need.
    let at_floors = rendered_chars(entries);
    let floors_fit = at_floors <= budget;
    let mut extra = if floors_fit {
        budget - at_floors
    } else {
        let mut emptied = 0;
        for &(index, _, _) in &messages {
            if let ReadEntry::Message { rendered, hidden } = &mut entries[index] {
                let empty = Truncation::empty();
                emptied += rendered.measured_chars(hidden, Some(&empty));
                rendered.truncation = Some(empty);
            }
        }
        budget
            .saturating_sub(rendered_chars(entries))
            .saturating_add(emptied)
    };
    messages.sort_by_key(|&(_, whole, _)| whole);
    let mut days_between = DaysBetweenEntries::of(entries, selected);
    let count = messages.len();
    for (position, (index, _, floor)) in messages.into_iter().enumerate() {
        let reserved = if floors_fit { floor } else { 0 };
        let ReadEntry::Message { rendered, hidden } = &mut entries[index] else {
            continue;
        };
        let days_now = days_between.chars();
        let room = reserved + extra / (count - position) + days_now;
        let chars_with_days_between = |truncation: Option<&Truncation>| {
            rendered.measured_chars(hidden, truncation)
                + days_between.chars_with(index, rendered.days(truncation))
        };
        let fitted = rendered.truncated_to_fit(room, chars_with_days_between);
        extra =
            (extra + reserved + days_now).saturating_sub(chars_with_days_between(fitted.as_ref()));
        days_between.set(index, rendered.days(fitted.as_ref()));
        rendered.truncation = fitted;
    }
}

/// The days of an entry's first and last timed records: the `day` records
/// between entries depend on them.
type EntryDays = (Option<Day>, Option<Day>);

/// The characters of the `day` records a read prints between its entries,
/// each entry given by its conversation's `ref=` and its [`EntryDays`]. The
/// records inside an entry count toward the entry's own characters.
fn day_records_between<'r>(entries: impl IntoIterator<Item = (&'r str, EntryDays)>) -> usize {
    let mut chars = 0;
    let mut last_ref = None;
    let mut days = DayRecords::below_header(None);
    for (full_ref, (first_day, last_day)) in entries {
        if last_ref != Some(full_ref) {
            last_ref = Some(full_ref);
            days.restart();
        }
        if let Some(day) = first_day.and_then(|day| days.record_before(day)) {
            chars += day.chars().count();
        }
        if let Some(last_day) = last_day {
            days.record_before(last_day);
        }
    }
    chars
}

/// The `day` records between a read's selected entries while a budget
/// truncates them: a truncation that moves an entry's last record to another
/// date adds or removes the one before the next entry.
struct DaysBetweenEntries {
    /// Each selected entry's index, its conversation's `ref=` and the days of
    /// its records as they print now.
    entries: Vec<(usize, String, EntryDays)>,
}

impl DaysBetweenEntries {
    fn of(entries: &[ReadEntry<'_>], selected: &[usize]) -> Self {
        let printed_days = |entry: &ReadEntry<'_>| match entry {
            ReadEntry::Message { rendered, .. } => rendered.days(rendered.truncation.as_ref()),
            ReadEntry::Hidden(_) => entry.days(None),
        };
        Self {
            entries: selected
                .iter()
                .map(|&index| {
                    let entry = &entries[index];
                    (
                        index,
                        entry.conversation().resolved.reference.full_ref(),
                        printed_days(entry),
                    )
                })
                .collect(),
        }
    }

    fn chars(&self) -> usize {
        day_records_between(
            self.entries
                .iter()
                .map(|(_, full_ref, days)| (full_ref.as_str(), *days)),
        )
    }

    /// [`Self::chars`] with the entry at `index` on `days`.
    fn chars_with(&self, index: usize, days: EntryDays) -> usize {
        day_records_between(self.entries.iter().map(|(entry, full_ref, entry_days)| {
            let days = if *entry == index { days } else { *entry_days };
            (full_ref.as_str(), days)
        }))
    }

    fn set(&mut self, index: usize, days: EntryDays) {
        for (entry, _, entry_days) in &mut self.entries {
            if *entry == index {
                *entry_days = days;
            }
        }
    }
}

/// A budget reserves room for this many first characters of an oversized
/// message, one too long for the room the budget leaves it. A truncated
/// message keeps them when the budget has room for every truncated message's
/// floor.
const TRUNCATION_FLOOR_CHARS: usize = 200;

/// A `continue read` record per conversation for the entries not in
/// `selected`: each run of consecutive messages as one ref, `,` between
/// refs, then the read's `--match` when it has one, then the read's flags.
fn continuation_records(spans: &[EntrySpan<'_>], selected: &BTreeSet<usize>) -> Vec<String> {
    let mut groups: Vec<OverBudgetEntries<'_, '_>> = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        if selected.contains(&index) {
            continue;
        }
        match groups
            .iter_mut()
            .find(|group| group.first.full_ref == span.full_ref)
        {
            Some(group) => group.add(span),
            None => {
                let mut group = OverBudgetEntries {
                    first: span,
                    runs: MessageRuns::default(),
                    flags: ContentVisibility::default(),
                };
                group.add(span);
                groups.push(group);
            }
        }
    }
    groups
        .iter()
        .map(|group| {
            continue_read_record(
                &group
                    .runs
                    .refs(&group.first.canonical, group.first.conversation.addresses),
                &group.first.slice_atoms,
                group.flags,
            )
        })
        .collect()
}

/// The entries a budget omits from one conversation.
struct OverBudgetEntries<'s, 'a> {
    first: &'s EntrySpan<'a>,
    runs: MessageRuns,
    flags: ContentVisibility,
}

impl<'s, 'a> OverBudgetEntries<'s, 'a> {
    fn add(&mut self, span: &'s EntrySpan<'a>) {
        span.push_continued_messages(&mut self.runs);
        self.flags.merge(span.read_flags);
    }
}

/// An entry's conversation and messages: the `over-budget=` atom and the
/// `continue read` records name them when a budget omits the entry.
#[derive(Clone, Debug)]
struct EntrySpan<'a> {
    full_ref: String,
    canonical: String,
    /// The entry's conversation, with the addresses of its messages and its
    /// request's range.
    conversation: ReadConversation<'a>,
    /// The entry's messages, or those its slice's `continue read` reads.
    messages: MessageRuns,
    /// The flags that show the entry's messages: the read's, and for a run
    /// of hidden messages those its messages need, or for a shown message
    /// whose only match is in a hidden part those that show the match.
    recipe_flags: ContentVisibility,
    /// The flags the read shows the entry's messages with, those of a
    /// call's address included.
    read_flags: ContentVisibility,
    /// True for an entry without content lines: a run of hidden messages,
    /// or a shown message whose only match is in a hidden part.
    is_hidden: bool,
    /// The atoms of a sliced read's slice, ` match=B9 context=3` or
    /// ` lines=4..9`, for an entry whose `continue read` repeats them; empty
    /// otherwise.
    slice_atoms: String,
    /// [`HiddenRun::matched`] for a run of hidden messages; true for a
    /// shown message whose only match is in a hidden part.
    matched: bool,
    /// For a [`ReadEntry::hidden_subagent_run`], the ordinal of the
    /// session's own message of its group; `None` for another entry, or in a
    /// session without messages of its own. A ref naming the run alone would
    /// show the sub-agent's messages; a ref of the group prints them as
    /// `hidden` records.
    own_message_of_group: Option<usize>,
}

impl<'a> EntrySpan<'a> {
    fn of(entry: &ReadEntry<'a>) -> Self {
        let conversation = entry.conversation();
        let own_message_of_group = entry
            .hidden_subagent_run()
            .and_then(|run| conversation.addresses.own_message_of_group(run.first()));
        let reference = &conversation.resolved.reference;
        let continuation = entry.slice_continuation();
        let (recipe_flags, read_flags, is_hidden, matched) = match entry {
            ReadEntry::Message { rendered, .. } => match rendered.hidden_match {
                Some(match_flags) => {
                    let mut flags = rendered.visibility;
                    flags.merge(match_flags);
                    (flags, rendered.visibility, true, true)
                }
                None => (rendered.visibility, rendered.visibility, false, false),
            },
            ReadEntry::Hidden(run) => (run.recipe_flags, run.read_flags, true, run.matched),
        };
        Self {
            matched,
            own_message_of_group,
            read_flags,
            full_ref: reference.full_ref(),
            canonical: reference.canonical(),
            conversation,
            messages: continuation.map_or_else(
                || entry.messages(),
                |continuation| continuation.messages.clone(),
            ),
            recipe_flags,
            is_hidden,
            slice_atoms: continuation
                .map(|continuation| continuation.atoms.clone())
                .unwrap_or_default(),
        }
    }

    /// Add the messages a read continuing from the entry reads: the
    /// entry's, after its [`Self::own_message_of_group`] unless `runs`
    /// already contain that message.
    fn push_continued_messages(&self, runs: &mut MessageRuns) {
        if let Some(ordinal) = self.own_message_of_group
            && !runs.contains(ordinal)
        {
            runs.push(ordinal, ordinal);
        }
        runs.extend(&self.messages);
    }
}

/// The `read` record of each run of one conversation's `selected` entries
/// whose messages are all hidden, as [`write_entries`] writes it after the
/// run.
fn recipes_showing_hidden_messages(
    spans: &[EntrySpan<'_>],
    selected: &BTreeSet<usize>,
) -> Vec<String> {
    let keeps_every_entry = selected.len() == spans.len();
    let shown = selected
        .iter()
        .map(|&index| &spans[index])
        .collect::<Vec<_>>();
    shown
        .chunk_by(|first, next| first.full_ref == next.full_ref)
        .filter_map(|run| recipe_showing_hidden_entries(run.iter().copied(), keeps_every_entry))
        .map(|recipe| recipe.record())
        .collect()
}

/// The conversation of `spans`, consecutive entries of one conversation,
/// with the addresses of its messages, the runs of their messages, the refs
/// of the requests a `--match` read matched them in, the read's slice and
/// the flags that show them, when none of the entries shows a message: for
/// a `read` record. The refs of the requests are left out when the read
/// doesn't keep every entry: its `read` record then names the runs, and its
/// `continue read` record the entries left out.
fn recipe_showing_hidden_entries<'s, 'a: 's>(
    spans: impl Iterator<Item = &'s EntrySpan<'a>>,
    keeps_every_entry: bool,
) -> Option<HiddenEntriesRecipe<'s, 'a>> {
    let mut first_span = None;
    let mut runs = MessageRuns::default();
    let mut matched_in: Vec<String> = Vec::new();
    let mut flags = ContentVisibility::default();
    for span in spans {
        if !span.is_hidden {
            return None;
        }
        first_span.get_or_insert(span);
        runs.extend(&span.messages);
        if span.matched && keeps_every_entry {
            let request = span.conversation.request_reference();
            if matched_in.last() != Some(&request) {
                matched_in.push(request);
            }
        }
        flags.merge(span.recipe_flags);
    }
    let first_span = first_span?;
    Some(HiddenEntriesRecipe {
        reference: &first_span.canonical,
        addresses: first_span.conversation.addresses,
        runs,
        matched_in,
        slice_atoms: &first_span.slice_atoms,
        flags,
    })
}

/// The `read` record of entries that hide every message: their
/// conversation's `ref=`, its addresses, the runs of their messages, the
/// refs of the requests a `--match` read matched them in, the read's slice
/// and the flags that show them.
struct HiddenEntriesRecipe<'s, 'a> {
    reference: &'s str,
    addresses: &'a MessageAddresses,
    runs: MessageRuns,
    matched_in: Vec<String>,
    slice_atoms: &'s str,
    flags: ContentVisibility,
}

impl HiddenEntriesRecipe<'_, '_> {
    /// The read of the requests a `--match` read matched the entries in,
    /// with its `--match`; else the read of the entries' runs, with the
    /// read's slice.
    fn record(&self) -> String {
        let refs = if self.matched_in.is_empty() {
            self.runs.refs(self.reference, self.addresses)
        } else {
            self.matched_in
                .iter()
                .map(|request| escape_atom(request))
                .collect()
        };
        read_record(&refs, self.slice_atoms, self.flags)
    }
}

/// The `over-budget=` atom: the refs reading the messages of the entries not
/// in `selected`, each run of consecutive omitted entries of one
/// conversation named on its own, each ref after its conversation's when
/// the read shows several. An omitted run of hidden sub-agent messages adds
/// the session's own message of its group: [`EntrySpan::own_message_of_group`].
fn over_budget_ranges(spans: &[EntrySpan<'_>], selected: &BTreeSet<usize>) -> String {
    let qualify = spans
        .first()
        .is_some_and(|first| spans.iter().any(|span| span.full_ref != first.full_ref));
    let omitted = (0..spans.len())
        .filter(|index| !selected.contains(index))
        .collect::<Vec<_>>();
    let mut refs = Vec::new();
    for run in omitted.chunk_by(|&first, &next| {
        next == first + 1 && spans[first].full_ref == spans[next].full_ref
    }) {
        let first = &spans[run[0]];
        let mut runs = MessageRuns::default();
        for &index in run {
            spans[index].push_continued_messages(&mut runs);
        }
        let prefix = if qualify {
            format!("{}:", first.canonical)
        } else {
            String::new()
        };
        refs.extend(
            runs.named(first.conversation.addresses)
                .into_iter()
                .map(|messages| format!("{prefix}{messages}")),
        );
    }
    if refs.is_empty() {
        "none".to_string()
    } else {
        refs.join(",")
    }
}

/// The entries containing a message inside `hit`.
fn hit_indices(entries: &[ReadEntry<'_>], hit: &ProtocolHit) -> BTreeSet<usize> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            (hit.is_of_hit_thread(entry)
                && hit.range.start <= entry.last_ordinal()
                && entry.first_ordinal() <= hit.range.end)
                .then_some(index)
        })
        .collect()
}

/// The part of a read its budget keeps first.
enum KeptEnd {
    /// The read's start, or the entries it keeps first and the entries
    /// around them.
    Start,
    RequestEnds(TailOrder),
}

impl KeptEnd {
    fn select(
        &self,
        entries: &[ReadEntry<'_>],
        units: &BudgetUnits,
        kept_first: Option<BTreeSet<usize>>,
        budget: Option<usize>,
        fixed_parts: ReadFixedParts<'_>,
    ) -> BudgetSelection {
        match self {
            Self::Start => select_for_budget(entries, units, kept_first, budget, fixed_parts),
            Self::RequestEnds(order) => {
                select_request_ends_for_budget(entries, units, order, budget, fixed_parts)
            }
        }
    }

    /// The entries of `selected` to omit next: the unit of the last entry
    /// outside `protected` from the read's start, or of the entry a tail
    /// read keeps last.
    fn next_to_omit(
        &self,
        selected: &[usize],
        protected: &BTreeSet<usize>,
        units: &BudgetUnits,
    ) -> Option<Vec<usize>> {
        let position = match self {
            Self::Start => selected
                .iter()
                .rposition(|index| !protected.contains(index))?,
            Self::RequestEnds(order) => order.position_kept_last(selected)?,
        };
        let unit = units.unit(selected[position]);
        Some(
            selected
                .iter()
                .copied()
                .filter(|index| unit.contains(index))
                .collect(),
        )
    }
}

/// The order a tail read's budget keeps entries in: each request's last
/// entry, from the last request to the first, then each request's
/// second-last entry, and so on.
struct TailOrder {
    entries_after_in_request: Vec<usize>,
    request: Vec<usize>,
}

impl TailOrder {
    fn new(request_entry_counts: &[usize]) -> Self {
        let mut entries_after_in_request = Vec::new();
        let mut request = Vec::new();
        for (request_index, &count) in request_entry_counts.iter().enumerate() {
            entries_after_in_request.extend((0..count).rev());
            request.extend(std::iter::repeat_n(request_index, count));
        }
        Self {
            entries_after_in_request,
            request,
        }
    }

    fn rank(&self, entry: usize) -> (usize, Reverse<usize>) {
        (
            self.entries_after_in_request[entry],
            Reverse(self.request[entry]),
        )
    }

    fn kept_first(&self) -> Vec<usize> {
        let mut entries = (0..self.request.len()).collect::<Vec<_>>();
        entries.sort_by_key(|&entry| self.rank(entry));
        entries
    }

    fn position_kept_last(&self, selected: &[usize]) -> Option<usize> {
        selected
            .iter()
            .enumerate()
            .max_by_key(|&(_, &entry)| self.rank(entry))
            .map(|(position, _)| position)
    }
}

#[derive(Debug)]
struct BudgetSelection {
    /// The entries a budget keeps.
    selected: Vec<usize>,
    /// The kept entries with a truncated body.
    truncated: BTreeSet<usize>,
    /// [`CompactReadLayout::full`]; `None` without a budget.
    full: Option<usize>,
}

impl BudgetSelection {
    fn everything(entries: &[ReadEntry<'_>], full: Option<usize>) -> Self {
        Self {
            selected: (0..entries.len()).collect(),
            truncated: BTreeSet::new(),
            full,
        }
    }
}

/// The parts of a read besides its entries and the header atoms that depend
/// on them.
#[derive(Clone, Copy, Debug, Default)]
struct ReadFixedParts<'h> {
    /// [`ReadHeader::fixed_atoms`].
    header_atoms: &'h str,
    /// The characters of the warning records after the entries.
    warning_chars: usize,
}

/// Each request's last units that fit `budget`, taken in the [`TailOrder`]
/// of their entries. An oversized unit is kept with its messages truncated
/// when their headers and their [`TRUNCATION_FLOOR_CHARS`] fit; a request
/// stops at its first unit that does not fit even so. The first unit kept
/// stays even over budget, for the body truncation that follows.
fn select_request_ends_for_budget(
    entries: &[ReadEntry<'_>],
    units: &BudgetUnits,
    order: &TailOrder,
    budget: Option<usize>,
    fixed_parts: ReadFixedParts<'_>,
) -> BudgetSelection {
    let Some(budget) = budget else {
        return BudgetSelection::everything(entries, None);
    };
    let layout = CompactReadLayout::new(entries, fixed_parts);
    if layout.fits_everything(budget) {
        return BudgetSelection::everything(entries, Some(layout.full));
    }
    let mut selected = BTreeSet::new();
    let mut truncated = BTreeSet::new();
    let mut stopped_requests = BTreeSet::new();
    let fits = |selected: &BTreeSet<usize>, truncated: &BTreeSet<usize>| {
        layout.rendered_chars(selected, truncated, budget) <= budget
    };
    for entry in order.kept_first() {
        let request = order.request[entry];
        if stopped_requests.contains(&request) || selected.contains(&entry) {
            continue;
        }
        let is_first_kept = selected.is_empty();
        let unit = units.unit(entry);
        selected.extend(unit.clone());
        if fits(&selected, &truncated) {
            continue;
        }
        let truncatable = unit
            .clone()
            .filter(|&member| layout.can_truncate(member))
            .collect::<Vec<_>>();
        if !truncatable.is_empty() {
            truncated.extend(truncatable);
            if fits(&selected, &truncated) {
                continue;
            }
        }
        if !is_first_kept {
            for member in unit {
                selected.remove(&member);
                truncated.remove(&member);
            }
            stopped_requests.insert(request);
        }
    }
    BudgetSelection {
        selected: selected.into_iter().collect(),
        truncated,
        full: Some(layout.full),
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct SelectionWork {
    serialized_entries: usize,
    candidate_checks: usize,
}

/// The characters of an entry's records alone, and its [`EntryDays`].
#[derive(Clone, Copy, Debug)]
struct EntrySize {
    chars: usize,
    days: EntryDays,
}

/// The length of every part of a read, to find the read of any selection of
/// its entries without writing it, and the budget printing every entry.
struct CompactReadLayout<'h, 'e> {
    parts: ReadPartSizes<'h, 'e>,
    /// The characters of the read of every entry whole, beside the digits
    /// of its `chars=`.
    everything_chars: usize,
    /// The smallest budget that the read of every entry whole fits: `full=`
    /// on the header of a read of any other selection.
    full: usize,
}

impl<'h, 'e> CompactReadLayout<'h, 'e> {
    fn new(entries: &[ReadEntry<'e>], fixed_parts: ReadFixedParts<'h>) -> Self {
        let parts = ReadPartSizes::new(entries, fixed_parts.header_atoms);
        let all = (0..entries.len()).collect::<BTreeSet<_>>();
        let everything_chars = parts.chars_beside_budget(&all, &BTreeSet::new(), None);
        Self {
            parts,
            everything_chars,
            full: smallest_budget_fitting(everything_chars + fixed_parts.warning_chars),
        }
    }

    /// True when the read of every entry whole fits `budget`.
    fn fits_everything(&self, budget: usize) -> bool {
        self.everything_chars + decimal_digits(budget) <= budget
    }

    fn can_truncate(&self, entry: usize) -> bool {
        self.parts.truncated[entry].is_some()
    }

    /// The characters of the read of `selected`, those in `truncated` at
    /// their floor, every record at full size.
    fn rendered_chars(
        &self,
        selected: &BTreeSet<usize>,
        truncated: &BTreeSet<usize>,
        budget: usize,
    ) -> usize {
        self.parts
            .chars_beside_budget(selected, truncated, Some(self.full))
            + decimal_digits(budget)
    }
}

/// The length of every part of a read: its entries' records, at full size
/// and at their floor, and the records and header atoms that depend on
/// them.
struct ReadPartSizes<'h, 'e> {
    whole: Vec<EntrySize>,
    /// Each entry with its content truncated to its
    /// [`TRUNCATION_FLOOR_CHARS`]; `None` for a run of hidden messages, or
    /// content no longer than that.
    truncated: Vec<Option<EntrySize>>,
    conversation_chars: Vec<usize>,
    /// The handle of the sub-agent each entry names and the characters of
    /// its legend record. A conversation's run prints each legend record
    /// once.
    legends: Vec<Option<(Handle, usize)>>,
    spans: Vec<EntrySpan<'e>>,
    /// The parts each entry hides: the header totals them.
    hidden: Vec<HiddenParts<'e>>,
    /// [`ReadHeader::fixed_atoms`].
    header_atoms: &'h str,
}

impl<'h, 'e> ReadPartSizes<'h, 'e> {
    fn new(entries: &[ReadEntry<'e>], header_atoms: &'h str) -> Self {
        let whole = entries
            .iter()
            .map(|entry| EntrySize {
                chars: entry.measured_chars(),
                days: entry.days(None),
            })
            .collect::<Vec<_>>();
        let truncated = entries
            .iter()
            .zip(&whole)
            .map(|(entry, whole)| match entry {
                ReadEntry::Message { rendered, hidden } => {
                    let floor = rendered.floor_truncation()?;
                    let chars = rendered.measured_chars(hidden, Some(&floor));
                    (chars < whole.chars).then(|| EntrySize {
                        chars,
                        days: entry.days(Some(&floor)),
                    })
                }
                ReadEntry::Hidden(_) => None,
            })
            .collect();
        Self {
            whole,
            truncated,
            conversation_chars: entries
                .iter()
                .map(|entry| {
                    conversation_record(entry.conversation().resolved)
                        .chars()
                        .count()
                })
                .collect(),
            legends: entries
                .iter()
                .map(|entry| {
                    entry
                        .legend()
                        .map(|subagent| (subagent.handle, subagent.legend().chars().count()))
                })
                .collect(),
            spans: entries.iter().map(EntrySpan::of).collect(),
            hidden: entries.iter().map(|entry| entry.hidden().clone()).collect(),
            header_atoms,
        }
    }

    /// The entry at its floor when it is in `truncated` and has one, else
    /// whole.
    fn size(&self, entry: usize, truncated: &BTreeSet<usize>) -> EntrySize {
        truncated
            .contains(&entry)
            .then(|| self.truncated[entry])
            .flatten()
            .unwrap_or(self.whole[entry])
    }

    /// The characters of the read of `selected`, those in `truncated` at
    /// their floor, every record at full size, with `full=` on a header
    /// whose `cut=` is not `none`, without the digits of `chars=`.
    fn chars_beside_budget(
        &self,
        selected: &BTreeSet<usize>,
        truncated: &BTreeSet<usize>,
        full: Option<usize>,
    ) -> usize {
        let header_atoms = self.header_atoms;
        let cut = read_cut(
            self.spans.len(),
            &selected.iter().copied().collect::<Vec<_>>(),
            !truncated.is_empty(),
        );
        let omitted = over_budget_ranges(&self.spans, selected);
        let mut hidden = HiddenParts::default();
        for &index in selected {
            hidden.add(&self.hidden[index]);
        }
        let mut chars = format!(
            "protocol agent-read cut={cut} chars={} over-budget={omitted}{header_atoms}{}\n",
            full_atom(&cut, full),
            hidden.total_atoms()
        )
        .chars()
        .count();
        chars += continuation_records(&self.spans, selected)
            .iter()
            .chain(&recipes_showing_hidden_messages(&self.spans, selected))
            .map(|record| record.chars().count())
            .sum::<usize>();
        let mut last_ref = None;
        let mut legends_written = HashSet::new();
        for index in selected {
            let full_ref = self.spans[*index].full_ref.as_str();
            if last_ref != Some(full_ref) {
                chars += self.conversation_chars[*index];
                last_ref = Some(full_ref);
                legends_written.clear();
            }
            if let Some((handle, legend_chars)) = self.legends[*index]
                && legends_written.insert(handle)
            {
                chars += legend_chars;
            }
            chars += self.size(*index, truncated).chars;
        }
        chars
            + day_records_between(selected.iter().map(|&index| {
                (
                    self.spans[index].full_ref.as_str(),
                    self.size(index, truncated).days,
                )
            }))
    }
}

/// A selection that grows from a read's start or hit, one neighbouring
/// unit at a time, while the entries fit `budget`.
struct GrowingSelection<'l, 'h, 'e> {
    layout: &'l CompactReadLayout<'h, 'e>,
    budget: usize,
    /// True without a hit: an oversized entry is kept truncated.
    truncates_to_fit: bool,
    selected: BTreeSet<usize>,
    truncated: BTreeSet<usize>,
    work: SelectionWork,
}

impl GrowingSelection<'_, '_, '_> {
    fn rendered_chars(&self) -> usize {
        self.layout
            .rendered_chars(&self.selected, &self.truncated, self.budget)
    }

    /// Add the entries of `unit` whole when they fit, or with its messages
    /// truncated to their [`TRUNCATION_FLOOR_CHARS`] when that fits and the
    /// selection truncates to fit.
    fn try_add(&mut self, unit: Range<usize>) -> bool {
        self.work.candidate_checks += 1;
        self.selected.extend(unit.clone());
        if self.rendered_chars() <= self.budget {
            return true;
        }
        let truncatable = unit
            .clone()
            .filter(|&entry| self.layout.can_truncate(entry))
            .collect::<Vec<_>>();
        if self.truncates_to_fit && !truncatable.is_empty() {
            self.truncated.extend(&truncatable);
            if self.rendered_chars() <= self.budget {
                return true;
            }
            for entry in &truncatable {
                self.truncated.remove(entry);
            }
        }
        for entry in unit {
            self.selected.remove(&entry);
        }
        false
    }
}

/// Consecutive entries a budget keeps or omits together.
struct BudgetUnits {
    /// The entries of each entry's unit.
    unit_of_entry: Vec<Range<usize>>,
}

impl BudgetUnits {
    /// A run of hidden sub-agent messages joins the unit of the entry before
    /// it in its group, in the same request; every other entry starts a
    /// unit. `request_entry_counts` counts each request's entries, in order.
    /// A page doesn't end between a session's own message and the `hidden`
    /// records after it: a sub-agent's ref would show those messages, and
    /// the own message's ref would print the message again.
    fn of(entries: &[ReadEntry<'_>], request_entry_counts: &[usize]) -> Self {
        let mut unit_of_entry: Vec<Range<usize>> = Vec::with_capacity(entries.len());
        for count in request_entry_counts {
            let request = unit_of_entry.len()..unit_of_entry.len() + count;
            for index in request.clone() {
                let start = match index.checked_sub(1) {
                    Some(previous)
                        if request.contains(&previous)
                            && entries[index]
                                .is_hidden_subagent_run_in_group_of(&entries[previous]) =>
                    {
                        unit_of_entry[previous].start
                    }
                    _ => index,
                };
                for unit in &mut unit_of_entry[start..] {
                    unit.end = index + 1;
                }
                unit_of_entry.push(start..index + 1);
            }
        }
        Self { unit_of_entry }
    }

    fn unit(&self, entry: usize) -> Range<usize> {
        self.unit_of_entry[entry].clone()
    }

    /// `entries` and the other entries of their units.
    fn whole_units(&self, entries: &BTreeSet<usize>) -> BTreeSet<usize> {
        entries.iter().flat_map(|&entry| self.unit(entry)).collect()
    }
}

fn select_for_budget(
    entries: &[ReadEntry<'_>],
    units: &BudgetUnits,
    kept_first: Option<BTreeSet<usize>>,
    budget: Option<usize>,
    fixed_parts: ReadFixedParts<'_>,
) -> BudgetSelection {
    select_for_budget_with_work(entries, units, kept_first, budget, fixed_parts).0
}

/// The read's first unit, or the entries `kept_first`, then the units next
/// to them while they fit `budget`. Without `kept_first`, an oversized entry
/// is kept truncated when its header and its [`TRUNCATION_FLOOR_CHARS`] fit,
/// and the selection continues with the entries after it. With it, the
/// entries around are shown whole or omitted.
fn select_for_budget_with_work(
    entries: &[ReadEntry<'_>],
    units: &BudgetUnits,
    kept_first: Option<BTreeSet<usize>>,
    budget: Option<usize>,
    fixed_parts: ReadFixedParts<'_>,
) -> (BudgetSelection, SelectionWork) {
    let work = SelectionWork {
        serialized_entries: entries.len(),
        candidate_checks: 0,
    };
    let Some(budget) = budget else {
        return (BudgetSelection::everything(entries, None), work);
    };
    let layout = CompactReadLayout::new(entries, fixed_parts);
    if layout.fits_everything(budget) {
        return (
            BudgetSelection::everything(entries, Some(layout.full)),
            work,
        );
    }

    let truncates_to_fit = kept_first.is_none();
    let mut selected = kept_first.unwrap_or_default();
    if selected.is_empty() && !entries.is_empty() {
        selected.extend(units.unit(0));
    }
    let mut growing = GrowingSelection {
        layout: &layout,
        budget,
        truncates_to_fit,
        selected,
        truncated: BTreeSet::new(),
        work,
    };
    if growing.truncates_to_fit && growing.rendered_chars() > budget {
        growing.truncated = growing
            .selected
            .iter()
            .copied()
            .filter(|&entry| layout.can_truncate(entry))
            .collect();
    }
    loop {
        let mut changed = false;
        if let Some(first) = growing.selected.first().copied()
            && first > 0
        {
            changed |= growing.try_add(units.unit(first - 1));
        }
        if let Some(last) = growing.selected.last().copied()
            && last + 1 < entries.len()
        {
            changed |= growing.try_add(units.unit(last + 1));
        }
        if !changed {
            break;
        }
    }

    (
        BudgetSelection {
            selected: growing.selected.into_iter().collect(),
            truncated: growing.truncated,
            full: Some(layout.full),
        },
        growing.work,
    )
}

/// `cut=`: `body` when a shown body is truncated, written before the omitted
/// ends from [`cut_marker`].
fn cut_atom(body_truncated: bool, omitted_ends: &str) -> String {
    const BODY: &str = "body";
    match (body_truncated, omitted_ends) {
        (false, _) => omitted_ends.to_string(),
        (true, "none") => BODY.to_string(),
        (true, _) => format!("{BODY}+{omitted_ends}"),
    }
}

fn read_cut(total: usize, selected: &[usize], body_truncated: bool) -> String {
    cut_atom(body_truncated, &cut_marker(total, selected))
}

fn cut_marker(total: usize, selected: &[usize]) -> String {
    if selected.len() == total {
        return "none".to_string();
    }
    let Some(first) = selected.first().copied() else {
        return "tail".to_string();
    };
    let last = selected.last().copied().unwrap_or(first);
    let mut parts = Vec::new();
    if first > 0 {
        parts.push("head");
    }
    if selected.windows(2).any(|pair| pair[1] != pair[0] + 1) || (first > 0 && last + 1 < total) {
        parts.push("hit");
    }
    if last + 1 < total {
        parts.push("tail");
    }
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join("+")
    }
}

pub(crate) fn budget_atom(budget: Option<usize>) -> String {
    budget
        .map(|budget| budget.to_string())
        .unwrap_or_else(|| "none".to_string())
}

/// The smallest budget N that fits `chars` characters plus the digits
/// `chars=N` prints.
pub(crate) fn smallest_budget_fitting(chars: usize) -> usize {
    let mut budget = chars;
    while chars + decimal_digits(budget) > budget {
        budget = chars + decimal_digits(budget);
    }
    budget
}

pub(crate) fn decimal_digits(number: usize) -> usize {
    number.checked_ilog10().map_or(1, |log| log as usize + 1)
}

/// ` full=N`, the budget printing everything, on a header whose `cut=` is not
/// `none`; empty when `cut=` is `none` or without a budget.
pub(crate) fn full_atom(cut: &str, full: Option<usize>) -> String {
    match full {
        Some(full) if cut != "none" => format!(" full={full}"),
        _ => String::new(),
    }
}

/// A tool result as `agent read` prints it: its texts
/// ([`tool_result_texts`]) on lines of their own, or, for content of another
/// shape, the content as JSON.
fn read_result_text(content: &Value) -> String {
    match tool_result_texts(content) {
        Some(texts) => texts.join("\n"),
        None => content.to_string(),
    }
}

/// True when [`read_result_text`] is not blank, without joining the texts.
fn read_result_has_text(content: &Value) -> bool {
    tool_result_texts(content).is_none_or(|texts| texts.iter().any(|text| !text.trim().is_empty()))
}

/// The first `SNIPPET_LIMIT` characters of `body`, without its leading and
/// trailing whitespace and with each inner run of whitespace as one space.
fn snippet(body: &str) -> String {
    let mut normalized = String::new();
    let mut chars = 0;
    for word in body.split_whitespace() {
        if chars >= SNIPPET_LIMIT {
            break;
        }
        if chars > 0 {
            normalized.push(' ');
            chars += 1;
        }
        normalized.push_str(word);
        chars += word.chars().count();
    }
    normalized.chars().take(SNIPPET_LIMIT).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::diagnostic::AgentErrorKind;
    use crate::agent::refs::{AgentConversationKey, AgentConversationRef};
    use crate::agent::test_support::{
        assert_each_budget_cuts_short_or_ends_with_warnings, atom, cuts_checking_full, day_record,
        lines_around, local_time, percent_decoded, record_time, source, subagent_text_message,
        text_message, text_message_at, warnings_of_two_kinds, written_at,
    };
    use crate::agent::transcript::AgentPartSource;
    use crate::log_entry::Tool;
    use serde_json::json;
    use std::path::PathBuf;

    fn resolved(filename: &str) -> ResolvedConversation {
        let key =
            AgentConversationKey::new("project with space", filename, PathBuf::from(filename));
        ResolvedConversation {
            reference: AgentConversationRef::from_parts("project with space", filename),
            key,
        }
    }

    fn transcript(messages: Vec<AgentMessage>) -> AgentTranscript {
        crate::agent::test_support::transcript(messages, "test.jsonl")
    }

    /// `--lines start..end`.
    fn line_range(start: usize, end: usize) -> MessageLineRange {
        MessageLineRange {
            start,
            end: Some(end),
        }
    }

    fn options() -> ProtocolOptions {
        ProtocolOptions {
            budget: Some(6000),
            tools: false,
            tool_results: false,
            thinking: false,
            subagents: false,
            window: TimeFilter::default(),
        }
    }

    /// A read entry for `rendered`, a message that does not hide a part.
    fn shown(rendered: RenderedMessage<'_>) -> ReadEntry<'_> {
        ReadEntry::Message {
            rendered: Box::new(rendered),
            hidden: HiddenParts::default(),
        }
    }

    /// An entry for each message of `transcript` that a read with default
    /// flags shows.
    fn shown_entries<'a>(
        resolved: &'a ResolvedConversation,
        transcript: &'a AgentTranscript,
        index: &'a TranscriptIndex<'a>,
    ) -> Vec<ReadEntry<'a>> {
        transcript
            .messages
            .iter()
            .filter_map(|message| {
                shown_message(
                    resolved,
                    message,
                    index,
                    options(),
                    CallLines::Collapsed,
                    Zone::System,
                )
            })
            .map(shown)
            .collect()
    }

    /// The records of the `selected` entries, at full size.
    fn written(entries: &[ReadEntry<'_>], selected: &[usize]) -> String {
        let mut writer = RecordWriter::new(RecordSize::Full, Zone::System);
        write_entries(&mut writer, entries, selected);
        writer.into_output()
    }

    fn legacy_select_for_budget(
        messages: &[ReadEntry<'_>],
        hit: Option<ProtocolHit>,
        budget: usize,
    ) -> Vec<usize> {
        let spans = messages.iter().map(EntrySpan::of).collect::<Vec<_>>();
        let render_chars = |selected: &BTreeSet<usize>, full: Option<usize>| {
            let selected_list = selected.iter().copied().collect::<Vec<_>>();
            let cut = read_cut(messages.len(), &selected_list, false);
            let header = format!(
                "protocol agent-read cut={cut} chars={budget}{} over-budget={}\n",
                full_atom(&cut, full),
                over_budget_ranges(&spans, selected)
            );
            let records = written(messages, &selected_list);
            let continuation = continuation_records(&spans, selected).concat();
            header.chars().count() + records.chars().count() + continuation.chars().count()
        };
        let all = (0..messages.len()).collect::<BTreeSet<_>>();
        let everything_chars = render_chars(&all, None);
        if everything_chars <= budget {
            return all.into_iter().collect();
        }
        let full = Some(smallest_budget_fitting(
            everything_chars - decimal_digits(budget),
        ));
        let render_chars = |selected: &BTreeSet<usize>| render_chars(selected, full);
        let mut selected = BTreeSet::new();
        if let Some(hit) = hit {
            for (index, entry) in messages.iter().enumerate() {
                if hit.is_of_hit_thread(entry)
                    && hit.range.start <= entry.first_ordinal()
                    && entry.first_ordinal() <= hit.range.end
                {
                    selected.insert(index);
                }
            }
        }
        if selected.is_empty() && !messages.is_empty() {
            selected.insert(0);
        }
        loop {
            let mut changed = false;
            if let Some(first) = selected.first().copied()
                && first > 0
            {
                selected.insert(first - 1);
                if render_chars(&selected) <= budget {
                    changed = true;
                } else {
                    selected.remove(&(first - 1));
                }
            }
            if let Some(last) = selected.last().copied()
                && last + 1 < messages.len()
            {
                selected.insert(last + 1);
                if render_chars(&selected) <= budget {
                    changed = true;
                } else {
                    selected.remove(&(last + 1));
                }
            }
            if !changed {
                break;
            }
        }
        selected.into_iter().collect()
    }

    #[test]
    fn compact_read_layout_matches_legacy_selection_with_linear_serialization() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(
            (1..=40)
                .map(|ordinal| {
                    text_message(
                        ordinal,
                        AgentMessageRole::User,
                        &format!("message {ordinal} {}", "🙂x".repeat(ordinal % 7 + 1)),
                    )
                })
                .collect(),
        );
        let index = TranscriptIndex::of(&transcript);
        let messages = shown_entries(&resolved, &transcript, &index);

        for budget in (100..=4_000).step_by(37) {
            let hit = ProtocolHit {
                subagent: None,
                conversation_full_ref: Some(resolved.reference.full_ref()),
                range: MessageRange::single(20),
            };
            let expected = legacy_select_for_budget(&messages, Some(hit.clone()), budget);
            let (actual, work) = select_for_budget_with_work(
                &messages,
                &BudgetUnits::of(&messages, &[messages.len()]),
                Some(hit_indices(&messages, &hit)),
                Some(budget),
                ReadFixedParts::default(),
            );

            assert_eq!(
                actual.selected, expected,
                "selection differs at budget {budget}"
            );
            assert_eq!(work.serialized_entries, messages.len());
            assert!(work.candidate_checks <= messages.len().saturating_mul(2));
        }
    }

    #[test]
    fn compact_read_layout_accounts_for_conversation_boundaries() {
        let first = resolved("first.jsonl");
        let second = resolved("second.jsonl");
        let first_transcript = transcript(
            (1..=8)
                .map(|ordinal| text_message(ordinal, AgentMessageRole::User, "alpha message"))
                .collect(),
        );
        let second_transcript = transcript(
            (1..=8)
                .map(|ordinal| text_message(ordinal, AgentMessageRole::User, "beta message"))
                .collect(),
        );
        let (first_index, second_index) = (
            TranscriptIndex::of(&first_transcript),
            TranscriptIndex::of(&second_transcript),
        );
        let messages = shown_entries(&first, &first_transcript, &first_index)
            .into_iter()
            .chain(shown_entries(&second, &second_transcript, &second_index))
            .collect::<Vec<_>>();

        for budget in (100..=2_000).step_by(29) {
            let expected = legacy_select_for_budget(&messages, None, budget);
            let (actual, work) = select_for_budget_with_work(
                &messages,
                &BudgetUnits::of(&messages, &[messages.len()]),
                None,
                Some(budget),
                ReadFixedParts::default(),
            );

            assert_eq!(
                actual.selected, expected,
                "selection differs at budget {budget}"
            );
            assert_eq!(work.serialized_entries, messages.len());
            assert!(work.candidate_checks <= messages.len().saturating_mul(2));
        }
    }

    /// Replies an hour apart from 21:00 UTC on 2026-10-14 cross a local
    /// midnight in every zone: `day` records separate some of them.
    #[test]
    fn compact_read_layout_counts_day_records_as_output_does() {
        let resolved = resolved("session.jsonl");
        let start = chrono::DateTime::parse_from_rfc3339("2026-10-14T21:00:00Z").unwrap();
        let transcript = transcript(
            (1..=40)
                .map(|ordinal| {
                    let written = start + chrono::Duration::hours(ordinal as i64);
                    text_message_at(
                        ordinal,
                        AgentMessageRole::Assistant,
                        &format!("reply {ordinal} {}", "x".repeat(ordinal % 5)),
                        &written.to_rfc3339(),
                    )
                })
                .collect(),
        );
        let index = TranscriptIndex::of(&transcript);
        let messages = shown_entries(&resolved, &transcript, &index);
        let days_written = written(&messages, &[0, 39])
            .lines()
            .filter(|line| line.starts_with("day "))
            .count();
        assert_eq!(days_written, 2);

        for budget in (100..=3_000).step_by(31) {
            let hit = ProtocolHit {
                subagent: None,
                conversation_full_ref: None,
                range: MessageRange::single(20),
            };
            let expected = legacy_select_for_budget(&messages, Some(hit.clone()), budget);
            let (actual, _) = select_for_budget_with_work(
                &messages,
                &BudgetUnits::of(&messages, &[messages.len()]),
                Some(hit_indices(&messages, &hit)),
                Some(budget),
                ReadFixedParts::default(),
            );

            assert_eq!(
                actual.selected, expected,
                "selection differs at budget {budget}"
            );
        }
    }

    /// ` full=N` of a truncated output whose unbudgeted output is
    /// `unbudgeted`: its characters with the digits of N in place of
    /// `chars=none`. `unbudgeted` doesn't print a `same=` record.
    fn full_atom_printing(unbudgeted: &str) -> String {
        let chars_beside_budget = unbudgeted.chars().count() - "none".len();
        format!(" full={}", smallest_budget_fitting(chars_beside_budget))
    }

    /// ` tz=` of an output without times, on test time.
    fn tz_now() -> String {
        tz_atom(output_offset(None, written_at()))
    }

    /// ` tz=` the offset of the UTC time `utc`.
    fn tz_at(utc: &str) -> String {
        tz_atom(output_offset(TimeSpan::of_timestamp(utc), written_at()))
    }

    #[test]
    fn escapes_header_atom_delimiters() {
        assert_eq!(escape_atom("a b%c=d|e\tf\ng"), "a%20b%25c%3Dd%7Ce%09f%0Ag");
    }

    #[test]
    fn read_defaults_hide_non_text_parts_and_frame_body_lines() {
        let resolved = resolved("session file.jsonl");
        let mut message = text_message(1, AgentMessageRole::Assistant, "hello\nprotocol fake");
        message.parts.push(AgentMessagePart::ToolUse {
            id: "toolu_1".to_string(),
            name: "Bash".to_string(),
            tool: Tool::Shell,
            input: json!({"command": "pwd"}),
            source: source(AgentMessageRole::Assistant),
        });
        message.parts.push(AgentMessagePart::Thinking {
            thinking: "secret".to_string(),
            source: source(AgentMessageRole::Assistant),
        });
        let transcript = transcript(vec![message]);
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            options(),
        )
        .unwrap();

        assert!(output.starts_with(&format!(
            "protocol agent-read cut=none chars=6000 policy=text over-budget=none{} hidden-tools=1 hidden-thinking=1\n",
            tz_now()
        )));
        assert!(output.contains("project=pr_"));
        assert!(!output.contains("path="));
        assert!(output.contains("| hello\n| protocol fake\n"));
        assert!(!output.contains("pwd"));
        assert!(!output.contains("secret"));
        assert!(!output.contains("\x1b["));
    }

    #[test]
    fn read_with_tools_shows_launching_calls_prompt() {
        let resolved = resolved("session.jsonl");
        let mut message = text_message(1, AgentMessageRole::Assistant, "Starting a reviewer.");
        message.parts.push(AgentMessagePart::ToolUse {
            id: "toolu_1".to_string(),
            name: "Agent".to_string(),
            tool: Tool::Agent,
            input: json!({"description": "Review the parser", "prompt": "Read src/parser.rs and list its defects."}),
            source: source(AgentMessageRole::Assistant),
        });
        let transcript = transcript(vec![message]);
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            ProtocolOptions {
                tools: true,
                ..options()
            },
        )
        .unwrap();

        assert!(
            output.contains("Read src/parser.rs and list its defects."),
            "{output}"
        );
    }

    #[test]
    fn read_preserves_hit_when_budget_truncates() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(
            (1..=7)
                .map(|index| {
                    text_message(
                        index,
                        AgentMessageRole::User,
                        &format!("message {index} with padding padding padding"),
                    )
                })
                .collect(),
        );
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: Some(MessageRange { start: 1, end: 7 }),
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            Some(ProtocolHit {
                subagent: None,
                conversation_full_ref: None,
                range: MessageRange::single(4),
            }),
            None,
            ProtocolOptions {
                budget: Some(800),
                ..options()
            },
        )
        .unwrap();

        assert!(output.starts_with("protocol agent-read cut="));
        assert!(output.lines().next().unwrap().contains("chars=800"));
        assert!(output.lines().next().unwrap().contains("over-budget="));
        assert!(output.contains("\nm4 user\n"), "{output}");
        assert!(output.contains("message 4 with padding"));
    }

    #[test]
    fn no_budget_read_emits_full_output_with_no_cut() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "one"),
            text_message(2, AgentMessageRole::Assistant, "two"),
        ]);
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            ProtocolOptions {
                budget: None,
                ..options()
            },
        )
        .unwrap();

        assert!(output.starts_with(&format!(
            "protocol agent-read cut=none chars=none policy=text over-budget=none{}\n",
            tz_now()
        )));
        assert!(output.contains("\nm1 user\n| one\n"), "{output}");
        assert!(output.contains("\nm2\n| two\n"), "{output}");
    }

    #[test]
    fn line_slice_returns_numbered_content_lines() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            "one\ntwo\nthree\nfour\nfive",
        )]);
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: Some(MessageRange::single(1)),
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            Some(&ReadSlice::Lines(line_range(2, 4))),
            options(),
        )
        .unwrap();

        assert!(
            output.contains("\nm1 slice=lines=2..4 anchor=ma_"),
            "{output}"
        );
        assert!(output.contains("|  2: two\n|  3: three\n|  4: four\n"));
        assert!(!output.contains("|  1: one"));
        assert!(!output.contains("|  5: five"));
    }

    #[test]
    fn match_slice_returns_merged_numbered_context_windows() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            "zero\nNeedle first\ntwo\nthree\nfour\nneedle second\nsix",
        )]);
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: Some(MessageRange::single(1)),
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            Some(&ReadSlice::Match {
                texts: vec!["needle".to_owned()],
                context: lines_around(1),
            }),
            options(),
        )
        .unwrap();

        assert!(output.contains("slice=match=needle context=1 matches=2 anchor=ma_"));
        assert!(output.contains("|  1: zero\n| >2: Needle first\n|  3: two\n| ...\n"));
        assert!(output.contains("|  5: four\n| >6: needle second\n|  7: six\n"));
        assert!(!output.contains("4: three"));
    }

    #[test]
    fn match_slice_of_multiple_texts_matches_lines_containing_any_of_them() {
        let transcript = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            "zero\nB9 first\ntwo\nthree\nfour\nb12 second\nsix\nseven\neight\nB9 and B12",
        )]);

        let output = read_slice(
            &transcript,
            ReadSlice::Match {
                texts: vec!["B9".to_owned(), "B12".to_owned()],
                context: lines_around(1),
            },
        );

        assert!(
            output.contains(" slice=match=B9 match=B12 context=1 matches=3 anchor=ma_"),
            "the record prints each text in the order typed and counts the lines \
             matching either, a line containing both once: {output}"
        );
        assert!(
            output.contains("| >2: B9 first\n|  3: two\n| ...\n|  5: four\n| >6: b12 second\n"),
            "each text matches its own line, case-insensitively: {output}"
        );
        assert!(
            output.ends_with("|  7: six\n| ...\n|  9: eight\n| >10: B9 and B12\n"),
            "a line containing both texts prints once: {output}"
        );
    }

    #[test]
    fn match_slice_reads_pipe_as_literal_text() {
        let transcript = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            "B9 alone\nB9|B12 together",
        )]);

        let output = read_slice(
            &transcript,
            ReadSlice::Match {
                texts: vec!["B9|B12".to_owned()],
                context: lines_around(0),
            },
        );

        assert!(
            output.contains(" slice=match=B9%7CB12 context=0 matches=1 ")
                && output.ends_with("\n| >2: B9|B12 together\n"),
            "`|` matches only a literal `|`: {output}"
        );
    }

    /// The `--match` read of `texts` of m1 of a session whose one message
    /// reads `haystack`.
    fn match_read_of_haystack(texts: &[&str]) -> String {
        let transcript = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            "haystack",
        )]);
        read_slice(
            &transcript,
            ReadSlice::Match {
                texts: texts.iter().map(|&text| text.to_owned()).collect(),
                context: lines_around(0),
            },
        )
    }

    /// The detail of the `literal-pipe` warning record of `read`, decoded.
    fn literal_pipe_detail(read: &str) -> Option<String> {
        let record = read
            .lines()
            .find(|line| line.starts_with("protocol agent-warning kind=literal-pipe "))?;
        let detail = atom(record, "detail")?;
        Some(percent_decoded(detail))
    }

    #[test]
    fn match_read_of_pipe_text_without_match_warns_with_flag_for_each_part() {
        let output = match_read_of_haystack(&["B9|B12"]);

        let header = output.lines().next().unwrap();
        assert!(
            header.contains(" matched-messages=0 ")
                && header.ends_with(" warnings=1 warning-records=1"),
            "the header counts the warning record: {header}"
        );
        assert!(
            output.ends_with(
                "\nprotocol agent-warning kind=literal-pipe detail=--match%20searched%20for%20the%20literal%20text%20B9%7CB12%3B%20to%20match%20any%20of%20several%20texts%2C%20repeat%20the%20flag:%20--match%20B9%20--match%20B12\n"
            ),
            "the warning record prints last: {output}"
        );
    }

    #[test]
    fn literal_pipe_warning_of_multiple_texts_names_first_pipe_text_and_lists_every_text() {
        let output = match_read_of_haystack(&["needle", "B9|B12", "pin"]);
        let two_pipe_texts = match_read_of_haystack(&["B9|B12", "B7|B8"]);

        assert_eq!(
            literal_pipe_detail(&output).as_deref(),
            Some(
                "--match searched for the literal text B9|B12; to match any of several texts, \
                 repeat the flag: --match needle --match B9 --match B12 --match pin"
            ),
            "the suggestion lists every text, the `|` text split in its place: {output}"
        );
        assert_eq!(
            literal_pipe_detail(&two_pipe_texts).as_deref(),
            Some(
                "--match searched for the literal text B9|B12; to match any of several texts, \
                 repeat the flag: --match B9 --match B12 --match B7 --match B8"
            ),
            "the detail names the first text containing `|` and splits each: {two_pipe_texts}"
        );
    }

    #[test]
    fn literal_pipe_suggestion_leaves_out_empty_parts_and_quotes_part_with_space() {
        let output = match_read_of_haystack(&["|B9||big cat|"]);

        assert_eq!(
            literal_pipe_detail(&output).as_deref(),
            Some(
                "--match searched for the literal text |B9||big cat|; to match any of several \
                 texts, repeat the flag: --match B9 --match \"big cat\""
            ),
            "the suggestion leaves out empty parts and quotes a part with a space: {output}"
        );
    }

    #[test]
    fn literal_pipe_suggestion_trims_spaces_around_parts() {
        let output = match_read_of_haystack(&["B9 | B12 | "]);

        assert_eq!(
            literal_pipe_detail(&output).as_deref(),
            Some(
                "--match searched for the literal text B9 | B12 | ; to match any of several \
                 texts, repeat the flag: --match B9 --match B12"
            ),
            "the suggestion trims the spaces around each part and leaves out a part \
             of spaces alone: {output}"
        );
    }

    #[test]
    fn literal_pipe_suggestion_of_text_with_one_part_lists_that_part() {
        let output = match_read_of_haystack(&["B9|"]);

        assert_eq!(
            literal_pipe_detail(&output).as_deref(),
            Some(
                "--match searched for the literal text B9|; to match any of several texts, \
                 repeat the flag: --match B9"
            ),
            "a text with one non-empty part warns with a flag for that part: {output}"
        );
    }

    #[test]
    fn literal_pipe_suggestion_quotes_unsplit_text_with_space() {
        let output = match_read_of_haystack(&["big cat", "B9|B12"]);

        assert_eq!(
            literal_pipe_detail(&output).as_deref(),
            Some(
                "--match searched for the literal text B9|B12; to match any of several texts, \
                 repeat the flag: --match \"big cat\" --match B9 --match B12"
            ),
            "the suggestion quotes a text with a space that it doesn't split: {output}"
        );
    }

    #[test]
    fn match_read_of_pipes_alone_doesnt_warn() {
        for texts in [&["||"][..], &[" | "]] {
            let output = match_read_of_haystack(texts);

            assert!(
                output.contains(" matched-messages=0 ") && !output.contains("literal-pipe"),
                "{texts:?}, a text without a non-empty part, doesn't print the warning: \
                 {output}"
            );
        }
    }

    #[test]
    fn literal_pipe_suggestion_lists_pipes_alone_as_typed_and_quoted() {
        let output = match_read_of_haystack(&["|", "B9|B12"]);

        assert_eq!(
            literal_pipe_detail(&output).as_deref(),
            Some(
                "--match searched for the literal text |; to match any of several texts, \
                 repeat the flag: --match \"|\" --match B9 --match B12"
            ),
            "the suggestion lists a text made only of `|` as typed, quoted: {output}"
        );
    }

    #[test]
    fn match_read_with_match_doesnt_warn_of_pipe_text() {
        let output = match_read_of_haystack(&["B9|B12", "hay"]);

        assert!(
            output.contains(" matched-messages=1 ") && !output.contains("literal-pipe"),
            "a read that matches doesn't print the warning: {output}"
        );
    }

    #[test]
    fn match_read_without_pipe_text_doesnt_warn() {
        let output = match_read_of_haystack(&["B9", "B12"]);

        assert!(
            output.contains(" matched-messages=0 ") && !output.contains("agent-warning"),
            "a read of texts without `|` doesn't print the warning: {output}"
        );
    }

    #[test]
    fn match_slice_shows_lines_before_and_after_each_match_as_its_sides_count_them() {
        let transcript = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            "zero\none\nNeedle\nthree\nfour\nfive",
        )]);
        let read_with = |before, after| {
            read_slice(
                &transcript,
                ReadSlice::Match {
                    texts: vec!["needle".to_owned()],
                    context: MatchContext { before, after },
                },
            )
        };

        let after_only = read_with(0, 2);
        let past_both_ends = read_with(5, 9);

        assert!(
            after_only.contains(" slice=match=needle before-context=0 after-context=2 matches=1 ")
                && after_only.ends_with("\n| >3: Needle\n|  4: three\n|  5: four\n"),
            "two lines after the match and none before: {after_only}"
        );
        assert!(
            past_both_ends.contains(" before-context=5 after-context=9 matches=1 ")
                && past_both_ends.contains("\n|  1: zero\n")
                && past_both_ends.ends_with("\n|  6: five\n"),
            "the message's first and last lines end the context: {past_both_ends}"
        );
    }

    #[test]
    fn match_read_of_one_message_without_a_match_prints_header_and_conversation_alone() {
        use AgentMessageRole::{Assistant, User};
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![
            text_message(1, User, "haystack"),
            message(
                2,
                Assistant,
                vec![call_with_id("t", "Bash", "cargo test", source(Assistant))],
            ),
        ]);
        let read_of = |ordinal| {
            format_read(
                &[ReadRequest {
                    resolved: &resolved,
                    transcript: &transcript,
                    range: Some(MessageRange::single(ordinal)),
                    subagent: None,
                    call: None,
                    shortened_to: None,
                    context_around_calls: None,
                }],
                None,
                Some(&ReadSlice::Match {
                    texts: vec!["needle".to_owned()],
                    context: lines_around(3),
                }),
                options(),
            )
            .unwrap()
        };

        for (ordinal, hidden) in [(1, ""), (2, " hidden-tools=1")] {
            let output = read_of(ordinal);
            let lines = output.lines().collect::<Vec<_>>();
            assert!(
                lines.len() == 2
                    && lines[0].contains(" matched-messages=0 ")
                    && lines[0].ends_with(&format!("{}{hidden}", tz_now()))
                    && lines[1].starts_with("conversation "),
                "m{ordinal} without a match prints the header, counting what it hides, \
                 and the conversation record alone: {output}"
            );
        }
    }

    /// The `--match needle` read of every message of `transcript`, with
    /// `options`.
    fn whole_session_match(transcript: &AgentTranscript, options: ProtocolOptions) -> String {
        format_read(
            &[whole_session_request(
                &resolved("session.jsonl"),
                transcript,
            )],
            None,
            Some(&ReadSlice::Match {
                texts: vec!["needle".to_owned()],
                context: lines_around(0),
            }),
            options,
        )
        .unwrap()
    }

    /// m1 and m3 contain `needle`; m2 and m4 don't, and m4 contains a call.
    fn needles_in_first_and_third_message() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let mut calling = text_message(4, Assistant, "no match here");
        calling
            .parts
            .push(call_with_id("t", "Bash", "cargo test", source(Assistant)));
        transcript(vec![
            text_message(1, User, "find the needle"),
            text_message(2, Assistant, "haystack"),
            text_message(3, User, "first line\nNeedle again"),
            calling,
        ])
    }

    #[test]
    fn match_read_of_several_messages_shows_each_with_a_matching_line_alone() {
        let output = whole_session_match(&needles_in_first_and_third_message(), options());

        let records = output
            .lines()
            .filter(|line| line.starts_with('m'))
            .collect::<Vec<_>>();
        assert!(
            output.starts_with(
                "protocol agent-read cut=none chars=6000 policy=text over-budget=none matched-messages=2 "
            ),
            "the header counts m1 and m3 as matched messages: {output}"
        );
        assert_eq!(records.len(), 2, "m1 and m3 alone print a record: {output}");
        assert!(
            records[0].starts_with("m1 user ")
                && records[0].contains(" slice=match=needle context=0 matches=1 anchor=ma_"),
            "m1 prints as a --match read of it alone prints it: {output}"
        );
        assert!(
            records[1].starts_with("m3 user ") && records[1].contains(" matches=1 anchor=ma_"),
            "m3 prints as a --match read of it alone prints it: {output}"
        );
        assert!(
            output.contains("| >2: Needle again\n"),
            "m3's matching line prints numbered: {output}"
        );
        assert!(
            !output.contains("haystack"),
            "m2, without a matching line, doesn't print: {output}"
        );
    }

    #[test]
    fn match_read_counts_parts_hidden_in_messages_it_doesnt_show() {
        let output = whole_session_match(&needles_in_first_and_third_message(), options());

        assert!(
            output.lines().next().unwrap().ends_with(" hidden-tools=1"),
            "m4's hidden call counts though m4 doesn't match: {output}"
        );
    }

    #[test]
    fn match_read_without_a_match_prints_header_and_conversation_record_alone() {
        let haystack = transcript(vec![
            text_message(1, AgentMessageRole::User, "hay"),
            text_message(2, AgentMessageRole::Assistant, "stack"),
        ]);

        let output = whole_session_match(&haystack, options());

        let lines = output.lines().collect::<Vec<_>>();
        assert!(
            lines.len() == 2
                && lines[0].contains(" matched-messages=0 ")
                && lines[1].starts_with("conversation "),
            "the header, counting 0 matched messages, and the conversation record \
             alone print: {output}"
        );
    }

    #[test]
    fn budgeted_match_read_names_matched_messages_it_leaves_out_over_budget() {
        let long_match = vec!["needle in a long line of text"; 20].join("\n");
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "find the needle"),
            text_message(2, AgentMessageRole::Assistant, "haystack"),
            text_message(3, AgentMessageRole::User, &long_match),
        ]);

        let leaving_out_m3 = (1..4_000)
            .map(|budget| whole_session_match(&transcript, with_budget(budget)))
            .find(|output| output.contains(" over-budget=m3 ") && output.ends_with('\n'))
            .expect("a budget prints a page leaving out the second matched message alone");

        assert!(
            leaving_out_m3.contains("\nm1 user ")
                && leaving_out_m3.contains("\ncontinue read refs=")
                && leaving_out_m3.contains(":m3 match=needle context=0 tools=false "),
            "m1 shows, and a `continue read` record reads m3 with the match: {leaving_out_m3}"
        );
    }

    /// m1 launches the sub-agent s1, whose 60 messages are m2 to m61; the
    /// session's own m2 to m301 follow. Every third of the sub-agent's
    /// messages and every fourth of the session's own contain `needle`.
    fn sparse_needles_in_long_session() -> AgentTranscript {
        let subagent = (2..=61).map(|ordinal| {
            let text = if ordinal % 3 == 0 { "needle" } else { "hay" };
            subagent_text_message(ordinal, "scout", &format!("{text} {ordinal}"))
        });
        let own = (62..=361).map(|ordinal| {
            let role = if ordinal % 2 == 0 {
                AgentMessageRole::User
            } else {
                AgentMessageRole::Assistant
            };
            let text = if ordinal % 4 == 0 { "needle" } else { "hay" };
            text_message(ordinal, role, &format!("{text} {ordinal}"))
        });
        transcript(
            std::iter::once(text_message(1, AgentMessageRole::User, "find the needles"))
                .chain(subagent)
                .chain(own)
                .collect(),
        )
    }

    /// The `--match` read of `texts` of `references`, each the session's ref
    /// or an address after it, in `transcript`.
    fn match_read_of_refs(
        transcript: &AgentTranscript,
        references: &[String],
        texts: &[&str],
        options: ProtocolOptions,
    ) -> String {
        let slice = ReadSlice::Match {
            texts: texts.iter().map(|&text| text.to_owned()).collect(),
            context: lines_around(0),
        };
        read_of_refs(transcript, references, Some(&slice), options)
    }

    /// The read of `references`, each the session's ref or an address after
    /// it, in `transcript`, with `slice`.
    fn read_of_refs(
        transcript: &AgentTranscript,
        references: &[String],
        slice: Option<&ReadSlice>,
        options: ProtocolOptions,
    ) -> String {
        let resolved = resolved("session.jsonl");
        let addresses = MessageAddresses::of_transcript(transcript);
        let read_refs = crate::agent::refs::parse_read_refs(references).unwrap();
        let requests = read_refs
            .iter()
            .map(|read_ref| {
                let range = read_ref
                    .range
                    .map(|range| addresses.resolve(range).unwrap());
                ReadRequest {
                    resolved: &resolved,
                    transcript,
                    range: range.map(|range| range.range),
                    subagent: read_ref.subagent.or(range.and_then(|range| range.subagent)),
                    call: None,
                    shortened_to: None,
                    context_around_calls: None,
                }
            })
            .collect::<Vec<_>>();
        format_read(&requests, None, slice, options).unwrap()
    }

    /// The messages of sub-agents s1 and s2 follow m1, alternating at
    /// ordinals 2 to 7; the session's own m2 to m5 follow at ordinals 8 to
    /// 11. s1's second message, at ordinal 4, contains `needle`.
    fn parallel_subagents_after_one_message() -> AgentTranscript {
        parallel_subagents_with_needles(&[4], 1)
    }

    /// [`parallel_subagents_after_one_message`] with `needle` in the messages
    /// at `needle_ordinals` alone, and m3's words repeated `m3_repeats` times
    /// on its one line.
    fn parallel_subagents_with_needles(
        needle_ordinals: &[usize],
        m3_repeats: usize,
    ) -> AgentTranscript {
        let text = |ordinal, words: &str| {
            let needle = if needle_ordinals.contains(&ordinal) {
                "needle"
            } else {
                "hay"
            };
            format!("{needle} {words}")
        };
        let subagents = (2..=7).map(|ordinal| {
            let (label, number) = if ordinal % 2 == 0 {
                ("scout-a", ordinal / 2)
            } else {
                ("scout-b", ordinal / 2)
            };
            subagent_text_message(ordinal, label, &text(ordinal, &format!("{label} {number}")))
        });
        let m3_words = vec!["summarise their reports"; m3_repeats].join(" ");
        let own = [
            (8, AgentMessageRole::Assistant, "both scouts reported"),
            (9, AgentMessageRole::User, m3_words.as_str()),
            (10, AgentMessageRole::Assistant, "scout-a read the notes"),
            (11, AgentMessageRole::User, "thanks"),
        ]
        .map(|(ordinal, role, words)| text_message(ordinal, role, &text(ordinal, words)));
        transcript(
            std::iter::once(text_message(1, AgentMessageRole::User, "launch two scouts"))
                .chain(subagents)
                .chain(own)
                .collect(),
        )
    }

    /// The `hidden` records of `read`, by address: `s1:m1..m3`.
    fn hidden_record_addresses(read: &str) -> Vec<&str> {
        read.lines()
            .filter(|line| line.contains(" hidden "))
            .map(|line| line.split(' ').next().unwrap())
            .collect()
    }

    /// The pages of `read_at` under each budget from 200 to 1000 in steps
    /// of 5 that end with a `continue read` record. An output cut short
    /// for `budget-too-small` doesn't end with a line break.
    fn truncated_pages(read_at: impl Fn(ProtocolOptions) -> String) -> Vec<String> {
        (200..=1_000)
            .step_by(5)
            .map(|budget| read_at(with_budget(budget)))
            .filter(|page| page.contains("\ncontinue read ") && page.ends_with('\n'))
            .collect()
    }

    /// The refs of the `read` record of `page`.
    fn read_record_refs(page: &str) -> Vec<&str> {
        page.lines()
            .find_map(|line| line.strip_prefix("read "))
            .and_then(|record| record.split(' ').next())
            .and_then(|refs| {
                refs.strip_prefix("refs=")
                    .or_else(|| refs.strip_prefix("ref="))
            })
            .map(|refs| refs.split(',').collect())
            .unwrap_or_default()
    }

    /// Two matching messages of s1, at ordinals 2 and 4, with s2's message
    /// at ordinal 3 between them, print one `hidden` record counting 2
    /// messages, and the header counts 2 hidden matching messages. On a
    /// truncated page omitting m3, the `read` record after that record names
    /// both from `s1:m1`.
    #[test]
    fn matching_messages_of_one_subagent_around_anothers_count_as_themselves() {
        let transcript = parallel_subagents_with_needles(&[2, 4, 9], 20);
        let reference = resolved("session.jsonl").reference.canonical();
        let read_at = |options| {
            match_read_of_refs(
                &transcript,
                std::slice::from_ref(&reference),
                &["needle"],
                options,
            )
        };
        let read = read_at(options());
        assert!(
            read.contains(" matched-messages=1 hidden-matched-messages=2 ")
                && read.lines().any(|line| {
                    line.starts_with("s1:m1..m2 hidden ") && line.ends_with(" subagent-messages=2")
                }),
            "s1's record and the header count s1's 2 matching messages: {read}"
        );
        let pages = truncated_pages(read_at)
            .into_iter()
            .filter(|page| page.contains("\ns1:m1..m2 hidden "))
            .collect::<Vec<_>>();
        assert!(
            !pages.is_empty()
                && pages.iter().all(|page| {
                    read_record_refs(page)
                        .iter()
                        .any(|reference| reference.contains(":s1:m1.."))
                }),
            "each truncated page printing s1's record names both matches in its read record:\n{}",
            pages.join("\n")
        );
    }

    /// s1's messages after m1 and after m2 print one `hidden` record after
    /// each, beside s2's record after m1.
    #[test]
    fn subagent_messages_after_two_own_messages_print_a_hidden_record_after_each() {
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "launch two scouts"),
            subagent_text_message(2, "scout-a", "scout-a 1"),
            subagent_text_message(3, "scout-b", "scout-b 1"),
            text_message(4, AgentMessageRole::User, "keep going"),
            subagent_text_message(5, "scout-a", "scout-a 2"),
            subagent_text_message(6, "scout-a", "scout-a 3"),
            text_message(7, AgentMessageRole::User, "thanks"),
        ]);
        let read = read_of_refs(
            &transcript,
            &[resolved("session.jsonl").reference.canonical()],
            None,
            options(),
        );

        assert_eq!(
            hidden_record_addresses(&read),
            ["s1:m1", "s2:m1", "s1:m2..m3"],
            "s1 prints a record after m1 and after m2: {read}"
        );
    }

    /// s1's matching messages at ordinals 2 and 4, and s2's at ordinal 5
    /// after its message at ordinal 3 that doesn't match, print as the
    /// `hidden` records `s1:m1..m2` and `s2:m2`. On a truncated page omitting
    /// m3, the `read` record after them names each sub-agent's messages
    /// once.
    #[test]
    fn read_record_after_interleaved_subagent_records_names_each_subagents_messages_once() {
        let transcript = parallel_subagents_with_needles(&[2, 4, 5, 9], 20);
        let reference = resolved("session.jsonl").reference.canonical();
        let read_at = |options| {
            match_read_of_refs(
                &transcript,
                std::slice::from_ref(&reference),
                &["needle"],
                options,
            )
        };
        let pages = truncated_pages(read_at)
            .into_iter()
            .filter(|page| page.contains("\ns1:m1..m2 hidden ") && page.contains("\ns2:m2 hidden "))
            .collect::<Vec<_>>();
        let names_each_once = |page: &String| {
            let threads = read_record_refs(page)
                .iter()
                .filter_map(|reference| reference.rsplit_once(':').map(|(thread, _)| thread))
                .map(|thread| thread.rsplit(':').next().unwrap_or_default())
                .collect::<Vec<_>>();
            ["s1", "s2"]
                .iter()
                .all(|thread| threads.iter().filter(|&named| named == thread).count() == 1)
        };
        assert!(
            !pages.is_empty() && pages.iter().all(names_each_once),
            "each truncated page printing both records names s1's and s2's messages once:\n{}",
            pages.join("\n")
        );
    }

    #[test]
    fn hidden_messages_of_parallel_subagents_print_one_hidden_record_per_subagent() {
        let read = read_of_refs(
            &parallel_subagents_after_one_message(),
            &[resolved("session.jsonl").reference.canonical()],
            None,
            options(),
        );

        let counts = read
            .lines()
            .filter(|line| line.contains(" hidden "))
            .map(|line| {
                let address = line.split(' ').next().unwrap();
                (address, line.ends_with(" subagent-messages=3"))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            counts,
            [("s1:m1..m3", true), ("s2:m1..m3", true)],
            "one `hidden` record per sub-agent follows m1, counting its 3 messages: {read}"
        );
    }

    #[test]
    fn hidden_messages_of_parallel_subagents_print_per_subagent_with_match_state() {
        let read = match_read_of_refs(
            &parallel_subagents_after_one_message(),
            &[resolved("session.jsonl").reference.canonical()],
            &["needle"],
            options(),
        );

        assert_eq!(
            hidden_record_addresses(&read),
            ["s1:m2"],
            "the matching message of s1 prints a `hidden` record of its own: {read}"
        );
    }

    #[test]
    fn budgeted_read_pages_through_parallel_subagents_without_their_refs() {
        /// The pages followed before the test stops a read that doesn't end.
        const MAX_PAGES: usize = 10;
        let transcript = parallel_subagents_after_one_message();
        let reference = resolved("session.jsonl").reference.canonical();
        let unbudgeted = read_of_refs(
            &transcript,
            std::slice::from_ref(&reference),
            None,
            options(),
        );
        let records_of = |read: &str| {
            read.lines()
                .filter(|line| line.starts_with('m') || line.starts_with('s'))
                .filter(|line| !line.starts_with("subagent "))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let mut differing = Vec::new();
        let mut paged = false;
        for budget in (200..800).step_by(5) {
            let mut references = vec![reference.clone()];
            let mut printed = Vec::new();
            let mut pages = 0;
            loop {
                let page = read_of_refs(&transcript, &references, None, with_budget(budget));
                pages += 1;
                if !page.ends_with('\n') {
                    printed.push("budget-too-small".to_owned());
                    break;
                }
                printed.extend(records_of(&page));
                let Some(record) = page.lines().find(|line| line.starts_with("continue read "))
                else {
                    break;
                };
                let refs = record
                    .split(' ')
                    .nth(2)
                    .unwrap()
                    .strip_prefix("refs=")
                    .unwrap();
                if refs.contains(":s") || pages == MAX_PAGES {
                    printed.push(format!("continues with {refs}"));
                    break;
                }
                references = refs.split(',').map(str::to_owned).collect();
            }
            let complete = printed == records_of(&unbudgeted);
            let too_small = printed
                .last()
                .is_some_and(|last| last == "budget-too-small");
            if !complete && !too_small {
                differing.push(format!("--budget {budget}: {printed:?}"));
            }
            paged |= complete && pages > 1;
        }
        assert!(
            paged && differing.is_empty(),
            "a budget pages through the read's records, and every budget pages through them or \
             reports budget-too-small:\n{}\n\
             unbudgeted:\n{unbudgeted}",
            differing.join("\n")
        );
    }

    /// The records and content lines of the messages `read` prints.
    fn printed_messages(read: &str) -> Vec<&str> {
        read.lines()
            .filter(|line| {
                let kind = line.split(' ').next().unwrap_or_default();
                ![
                    "protocol",
                    "conversation",
                    "subagent",
                    "day",
                    "continue",
                    "read",
                ]
                .contains(&kind)
            })
            .collect()
    }

    #[test]
    fn budgeted_match_read_continues_from_first_left_out_match_to_address_end() {
        let transcript = sparse_needles_in_long_session();
        let reference = resolved("session.jsonl").reference.canonical();
        let budget = 1_200;
        let cases = [
            (&["needle"][..], " match=needle context=0 "),
            (
                &["needle", "hay 3"],
                " match=needle match=hay%203 context=0 ",
            ),
        ]
        .into_iter()
        .flat_map(|(texts, recipe_atoms)| {
            [
                (reference.clone(), every_flag()),
                (format!("{reference}:m2.."), options()),
                (format!("{reference}:s1"), options()),
            ]
            .map(|(address, options)| (texts, recipe_atoms, address, options))
        });
        for (texts, recipe_atoms, address, options) in cases {
            let unbudgeted = match_read_of_refs(
                &transcript,
                std::slice::from_ref(&address),
                texts,
                ProtocolOptions {
                    budget: None,
                    ..options
                },
            );
            let budgeted = |references: &[String], options| {
                match_read_of_refs(
                    &transcript,
                    references,
                    texts,
                    ProtocolOptions {
                        budget: Some(budget),
                        ..options
                    },
                )
            };
            let first_page = budgeted(std::slice::from_ref(&address), options);
            let header = first_page.lines().next().unwrap();
            let over_budget = atom(header, "over-budget").unwrap();
            assert!(
                over_budget.split(',').count() <= 2,
                "{address}: one range of the session's own messages and one of a \
                 sub-agent's: {header}"
            );
            assert_eq!(
                atom(header, "matched-messages"),
                atom(unbudgeted.lines().next().unwrap(), "matched-messages"),
                "{address}: the header counts the matched messages left out too"
            );

            let mut printed = Vec::new();
            let mut page = first_page.clone();
            loop {
                assert!(
                    page.chars().count() <= budget,
                    "{address}: each page fits the budget: {page}"
                );
                printed.extend(printed_messages(&page).into_iter().map(str::to_owned));
                let Some(recipe) = page.lines().find(|line| line.starts_with("continue read "))
                else {
                    break;
                };
                assert!(
                    recipe.contains(recipe_atoms),
                    "{address}: the recipe carries each --match text: {recipe}"
                );
                let flag = |name| atom(recipe, name) == Some("true");
                let refs = [atom(recipe, "refs").unwrap().to_owned()];
                page = budgeted(
                    &refs,
                    ProtocolOptions {
                        tools: flag("tools"),
                        tool_results: flag("tool-results"),
                        thinking: flag("thinking"),
                        subagents: flag("subagents"),
                        ..options
                    },
                );
            }
            assert!(
                first_page.contains("\ncontinue read "),
                "{address}: the budget leaves matched messages out: {first_page}"
            );
            assert_eq!(
                printed,
                printed_messages(&unbudgeted),
                "{address} {texts:?}: following the recipes prints what the unbudgeted read \
                 prints"
            );
        }
    }

    /// The read of `lines` of m1, `one` and `two`.
    fn read_lines_of_two_line_message(lines: MessageLineRange) -> Result<String> {
        let transcript = transcript(vec![text_message(1, AgentMessageRole::User, "one\ntwo")]);
        format_read(
            &[ReadRequest {
                resolved: &resolved("session.jsonl"),
                transcript: &transcript,
                range: Some(MessageRange::single(1)),
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            Some(&ReadSlice::Lines(lines)),
            options(),
        )
    }

    #[test]
    fn line_slice_ending_past_message_end_reads_to_its_last_line() {
        let output = read_lines_of_two_line_message(line_range(2, 9)).unwrap();

        assert!(output.contains(" slice=lines=2..2 "), "{output}");
        assert!(output.contains(" 2: two\n"), "{output}");
        assert!(!output.contains(" 1: one"), "{output}");
    }

    #[test]
    fn open_line_slice_reads_to_messages_last_line() {
        let open = read_lines_of_two_line_message(MessageLineRange {
            start: 2,
            end: None,
        })
        .unwrap();
        let closed = read_lines_of_two_line_message(line_range(2, 2)).unwrap();

        assert_eq!(open, closed, "`2..` reads as `2..2`");
    }

    #[test]
    fn line_slice_starting_past_message_end_is_out_of_range() {
        let error = read_lines_of_two_line_message(line_range(3, 4)).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("starts after message m1's last line, 2"),
            "{error}"
        );
    }

    #[test]
    fn sliced_message_truncates_content_within_budget() {
        let resolved = resolved("session.jsonl");
        let body = (1..=20)
            .map(|line| format!("needle line {line} with padding padding"))
            .collect::<Vec<_>>()
            .join("\n");
        let transcript = transcript(vec![text_message(1, AgentMessageRole::User, &body)]);
        let sliced = |budget| {
            format_read(
                &[ReadRequest {
                    resolved: &resolved,
                    transcript: &transcript,
                    range: Some(MessageRange::single(1)),
                    subagent: None,
                    call: None,
                    shortened_to: None,
                    context_around_calls: None,
                }],
                None,
                Some(&ReadSlice::Match {
                    texts: vec!["needle".to_owned()],
                    context: lines_around(0),
                }),
                ProtocolOptions {
                    budget,
                    ..options()
                },
            )
            .unwrap()
        };

        let output = sliced(Some(420));

        assert!(output.starts_with(&format!(
            "protocol agent-read cut=body chars=420{} policy=text over-budget=none matched-messages=1{}\n",
            full_atom_printing(&sliced(None)),
            tz_now()
        )));
        assert!(
            output.contains("| >1: needle line 1"),
            "the truncated body keeps the first matching line: {output}"
        );
        assert!(output.chars().count() <= 420);
        assert!(
            output
                .lines()
                .any(|line| is_over_budget_record(line) && line.ends_with("..20")),
            "{output}"
        );
    }

    /// m1 holds two lines of text and two calls; m2 holds the first call's
    /// result.
    fn text_and_two_calls() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let at = |second: u32| format!("2026-10-14T15:41:{second:02}Z");
        let mut announcing = text_message_at(1, Assistant, "one\ntwo", &at(20));
        announcing.parts.extend([
            call_with_id("t", "Bash", "cargo test", source_at(Assistant, &at(25))),
            call_with_id("b", "Bash", "cargo build", source_at(Assistant, &at(26))),
        ]);
        transcript(vec![
            announcing,
            message(2, User, vec![result_for("t", "ok", source(User))]),
        ])
    }

    fn read_slice(transcript: &AgentTranscript, slice: ReadSlice) -> String {
        format_read(
            &[ReadRequest {
                resolved: &resolved("session.jsonl"),
                transcript,
                range: Some(MessageRange::single(1)),
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            Some(&slice),
            ProtocolOptions {
                tools: true,
                ..options()
            },
        )
        .unwrap()
    }

    #[test]
    fn slice_prints_calls_lines_below_calls_record_and_messages_record_without_lines() {
        let output = read_slice(
            &text_and_two_calls(),
            ReadSlice::Match {
                texts: vec!["cargo test".to_owned()],
                context: lines_around(0),
            },
        );

        let lines = output.lines().skip(3).collect::<Vec<_>>();
        let at = |second: u32| {
            let time = format!("2026-10-14T15:41:{second:02}Z");
            record_time(&time, &time)
        };
        assert!(
            lines[0].starts_with(&format!(
                "m1{} slice=match=cargo%20test context=0 matches=1 anchor=ma_",
                record_time("2026-10-14T15:41:20Z", "2026-10-14T15:41:26Z")
            )),
            "{output}"
        );
        assert_eq!(
            lines[1..],
            [
                format!("m1.1{} result=m2", at(25)),
                "| >3: Bash: cargo test".to_owned()
            ],
            "{output}"
        );
    }

    #[test]
    fn line_slice_numbers_its_lines_as_message_does_across_records() {
        let output = read_slice(&text_and_two_calls(), ReadSlice::Lines(line_range(2, 4)));

        let lines = output.lines().skip(3).collect::<Vec<_>>();
        assert!(lines[0].contains(" slice=lines=2..4 "), "{output}");
        assert_eq!(lines[1], "|  2: two", "{output}");
        assert!(lines[2].starts_with("m1.1 "), "{output}");
        assert_eq!(lines[3], "|  3: Bash: cargo test", "{output}");
        assert!(lines[4].starts_with("m1.2 "), "{output}");
        assert_eq!(lines[5], "|  4: Bash: cargo build", "{output}");
        assert_eq!(lines.len(), 6, "{output}");
    }

    #[test]
    fn oversized_read_without_hit_respects_budget_with_header_only_cut() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![text_message(
            1,
            AgentMessageRole::User,
            &"x".repeat(500),
        )]);
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            ProtocolOptions {
                budget: Some(80),
                ..options()
            },
        )
        .unwrap();

        assert!(output.starts_with("protocol agent-read cut="));
        assert!(output.chars().count() <= 80);
    }

    #[test]
    fn oversized_hit_message_is_truncated_inside_message() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "before"),
            text_message(2, AgentMessageRole::Assistant, &"界".repeat(500)),
            text_message(3, AgentMessageRole::User, "after"),
        ]);
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            Some(ProtocolHit {
                subagent: None,
                conversation_full_ref: None,
                range: MessageRange::single(2),
            }),
            None,
            ProtocolOptions {
                budget: Some(500),
                ..options()
            },
        )
        .unwrap();

        assert!(output.chars().count() <= 500);
        assert!(output.contains("\nm2\n"), "{output}");
        assert!(
            output.contains(&format!(
                "\nm2 over-budget lines=1..1\nread ref={}:m2 lines=1..1 tools=false tool-results=false thinking=false subagents=false\n",
                resolved.reference.canonical()
            )),
            "{output}"
        );
    }

    #[test]
    fn multiple_hit_messages_share_hard_budget() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(
            (1..=4)
                .map(|ordinal| {
                    text_message(
                        ordinal,
                        AgentMessageRole::Assistant,
                        &format!("hit {ordinal} {}", "x".repeat(300)),
                    )
                })
                .collect(),
        );
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            Some(ProtocolHit {
                subagent: None,
                conversation_full_ref: None,
                range: MessageRange { start: 2, end: 3 },
            }),
            None,
            ProtocolOptions {
                budget: Some(420),
                ..options()
            },
        )
        .unwrap();

        assert!(output.chars().count() <= 420);
        assert!(output.contains("\nm2\n"), "{output}");
        assert!(output.contains("\nm3\n"), "{output}");
        assert!(output.contains("over-budget=m1,m4"));
    }

    #[test]
    fn read_sanitizes_visible_text_tools_results_and_thinking() {
        let resolved = resolved("session.jsonl");
        let mut message = text_message(1, AgentMessageRole::Assistant, "safe\u{1b}[31mred");
        message.parts.extend([
            AgentMessagePart::ToolUse {
                id: "toolu_1".to_string(),
                name: "Ba\u{1b}]0;title\u{7}sh".to_string(),
                tool: Tool::Shell,
                input: json!({"command": "pwd"}),
                source: source(AgentMessageRole::Assistant),
            },
            AgentMessagePart::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: Some(json!("ok\u{1b}[2Jdone")),
                source: source(AgentMessageRole::User),
            },
            AgentMessagePart::Thinking {
                thinking: "think\u{0}ing".to_string(),
                source: source(AgentMessageRole::Assistant),
            },
        ]);
        let transcript = transcript(vec![message]);
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            ProtocolOptions {
                tools: true,
                tool_results: true,
                thinking: true,
                ..options()
            },
        )
        .unwrap();

        assert!(output.contains("safered"));
        assert!(output.contains("| Bash: pwd\n"));
        assert!(output.contains("okdone"));
        assert!(output.contains("thinking: thinking"));
        assert!(!output.contains('\u{1b}'));
        assert!(!output.contains('\u{0}'));
    }

    #[test]
    fn qualified_hit_only_matches_target_conversation() {
        let first = resolved("first.jsonl");
        let second = resolved("second.jsonl");
        let first_transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "first one padding padding"),
            text_message(2, AgentMessageRole::User, "first two padding padding"),
        ]);
        let second_transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "second one padding padding"),
            text_message(2, AgentMessageRole::User, "second two padding padding"),
        ]);
        let output = at_smallest_fitting_budget(|budget| {
            format_read(
                &[
                    whole_session_request(&first, &first_transcript),
                    whole_session_request(&second, &second_transcript),
                ],
                Some(ProtocolHit {
                    subagent: None,
                    conversation_full_ref: Some(second.reference.full_ref()),
                    range: MessageRange::single(2),
                }),
                None,
                with_budget(budget),
            )
            .unwrap()
        });

        assert!(output.contains("second two padding padding"), "{output}");
        assert!(!output.contains("first two padding padding"), "{output}");
    }

    #[test]
    fn snippet_truncates_to_eighty_characters() {
        assert_eq!(snippet(&"a".repeat(100)).chars().count(), SNIPPET_LIMIT);
    }

    #[test]
    fn snippet_shows_each_whitespace_run_as_one_space() {
        let body = format!(" \n first\n\n  second\t{}", "word ".repeat(40));

        assert_eq!(
            snippet(&body),
            format!("first second {}", "word ".repeat(40))
                .chars()
                .take(SNIPPET_LIMIT)
                .collect::<String>()
        );
    }

    #[test]
    fn subagent_messages_are_hidden_by_default_and_visible_with_option() {
        let resolved = resolved("session.jsonl");
        let mut subagent = text_message(2, AgentMessageRole::Assistant, "subagent hidden text");
        subagent.parent_tool_use_id = Some("agent-abcdef".to_string());
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "question"),
            subagent,
            text_message(3, AgentMessageRole::Assistant, "answer"),
        ]);

        let hidden = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            options(),
        )
        .unwrap();
        let visible = format_read(
            &[ReadRequest {
                resolved: &resolved,
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            ProtocolOptions {
                subagents: true,
                ..options()
            },
        )
        .unwrap();

        assert!(!hidden.contains("subagent hidden text"));
        assert!(visible.contains("\nm2\n"), "{visible}");
        assert!(visible.contains("subagent hidden text"));
    }

    fn source_at(role: AgentMessageRole, timestamp: &str) -> AgentPartSource {
        AgentPartSource {
            timestamp: Some(timestamp.to_owned()),
            ..source(role)
        }
    }

    fn call(name: &str, tool: Tool, input: Value, source: AgentPartSource) -> AgentMessagePart {
        AgentMessagePart::ToolUse {
            id: format!("toolu_{name}"),
            name: name.to_owned(),
            tool,
            input,
            source,
        }
    }

    fn shell_call(name: &str, command: &str, source: AgentPartSource) -> AgentMessagePart {
        call(name, Tool::Shell, json!({"command": command}), source)
    }

    fn tool_result(content: Option<Value>, source: AgentPartSource) -> AgentMessagePart {
        AgentMessagePart::ToolResult {
            tool_use_id: "toolu_1".to_owned(),
            content,
            source,
        }
    }

    fn thinking(text: &str, source: AgentPartSource) -> AgentMessagePart {
        AgentMessagePart::Thinking {
            thinking: text.to_owned(),
            source,
        }
    }

    fn message(
        ordinal: usize,
        role: AgentMessageRole,
        parts: Vec<AgentMessagePart>,
    ) -> AgentMessage {
        AgentMessage {
            parts,
            ..text_message(ordinal, role, "")
        }
    }

    fn read(
        transcript: &AgentTranscript,
        range: Option<MessageRange>,
        options: ProtocolOptions,
    ) -> String {
        format_read(
            &[ReadRequest {
                resolved: &resolved("session.jsonl"),
                transcript,
                range,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            options,
        )
        .unwrap()
    }

    fn every_flag() -> ProtocolOptions {
        ProtocolOptions {
            tools: true,
            tool_results: true,
            thinking: true,
            subagents: true,
            ..options()
        }
    }

    /// The record lines of `output`, without message bodies.
    fn records(output: &str) -> Vec<&str> {
        output
            .lines()
            .filter(|line| !line.starts_with('|'))
            .collect()
    }

    /// The address opening each message, call and hidden record of `output`:
    /// `m7`, `m7.2` or `m7..m9`. A truncated message's `over-budget` record is
    /// left out.
    fn addresses(output: &str) -> Vec<&str> {
        records(output)
            .into_iter()
            .filter(|record| !is_over_budget_record(record))
            .filter_map(|record| record.split_whitespace().next())
            .filter(|address| {
                let message = match address.split_once(':') {
                    Some((handle, message)) if handle.starts_with('s') => message,
                    _ => address,
                };
                message
                    .strip_prefix('m')
                    .is_some_and(|rest| rest.starts_with(|first: char| first.is_ascii_digit()))
            })
            .collect()
    }

    /// m2..m5 hold calls, results and thinking alone: a read with default
    /// flags shows m1 and m6.
    fn session_with_a_tool_run() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(vec![
            text_message(1, User, "Check the sheets"),
            message(
                2,
                Assistant,
                vec![shell_call(
                    "PowerShell",
                    "pwsh -File check.ps1",
                    source_at(Assistant, "2026-10-14T15:41:28Z"),
                )],
            ),
            message(
                3,
                User,
                vec![tool_result(
                    Some(json!("3 sheets")),
                    source_at(User, "2026-10-14T15:41:30Z"),
                )],
            ),
            message(
                4,
                Assistant,
                vec![
                    thinking("compare them", source_at(Assistant, "2026-10-14T15:41:40Z")),
                    shell_call(
                        "Bash",
                        "git diff",
                        source_at(Assistant, "2026-10-14T15:41:41Z"),
                    ),
                ],
            ),
            message(
                5,
                User,
                vec![tool_result(
                    Some(json!("no diff")),
                    source_at(User, "2026-10-14T15:42:05Z"),
                )],
            ),
            text_message(6, Assistant, "All three sheets are active."),
        ])
    }

    #[test]
    fn run_of_messages_flags_hide_whole_shows_as_one_hidden_record() {
        let output = read(&session_with_a_tool_run(), None, options());

        let records = records(&output);
        assert_eq!(
            records[0],
            format!(
                "protocol agent-read cut=none chars=6000 policy=text over-budget=none{} hidden-tools=2 hidden-tool-results=2 hidden-thinking=1",
                tz_at("2026-10-14T15:41:28Z")
            )
        );
        assert_eq!(
            records[2..],
            [
                "m1 user".to_owned(),
                day_record("2026-10-14T15:41:28Z"),
                format!(
                    "m2..m5 hidden{} tools=2 tool-results=2 thinking=1",
                    record_time("2026-10-14T15:41:28Z", "2026-10-14T15:42:05Z")
                ),
                "m6".to_owned(),
            ],
            "{output}"
        );
    }

    #[test]
    fn read_with_every_flag_doesnt_report_hidden_part() {
        let output = read(&session_with_a_tool_run(), None, every_flag());

        assert!(!output.contains(" hidden-"), "{output}");
        assert!(!output.contains(" hidden "), "{output}");
        assert_eq!(
            addresses(&output),
            ["m1", "m2.1", "m3", "m4", "m4.1", "m5", "m6"],
            "{output}"
        );
    }

    #[test]
    fn shown_message_names_its_hidden_calls_and_counts_its_other_hidden_parts() {
        use AgentMessageRole::Assistant;
        let mut mixed = text_message(1, Assistant, "I'll write the script and run it.");
        mixed.parts.extend([
            call(
                "Write",
                Tool::Write,
                json!({"file_path": "check.ps1", "content": "Get-Date"}),
                source(Assistant),
            ),
            thinking("it needs a header", source(Assistant)),
            shell_call("PowerShell", "pwsh -File check.ps1", source(Assistant)),
            tool_result(Some(json!("ok")), source(Assistant)),
        ]);
        let transcript = transcript(vec![mixed]);
        let hidden_atoms = |options| -> Vec<String> {
            read(&transcript, None, options)
                .lines()
                .find(|line| *line == "m1" || line.starts_with("m1 "))
                .unwrap()
                .split_whitespace()
                .filter(|atom| atom.starts_with("hidden-"))
                .map(str::to_owned)
                .collect()
        };

        assert_eq!(
            hidden_atoms(options()),
            [
                "hidden-tools=Write,PowerShell",
                "hidden-tool-results=1",
                "hidden-thinking=1"
            ]
        );
        assert_eq!(
            hidden_atoms(ProtocolOptions {
                tools: true,
                ..options()
            }),
            ["hidden-tool-results=1", "hidden-thinking=1"]
        );
        assert!(hidden_atoms(every_flag()).is_empty());
    }

    #[test]
    fn part_without_text_doesnt_count_as_hidden() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "question"),
            message(
                2,
                Assistant,
                vec![
                    thinking("", source(Assistant)),
                    tool_result(None, source(Assistant)),
                    tool_result(Some(json!("  \n")), source(Assistant)),
                ],
            ),
            text_message(3, Assistant, "answer"),
        ]);

        let output = read(&transcript, None, options());

        assert!(!output.contains("hidden"), "{output}");
    }

    #[test]
    fn read_result_has_text_when_its_text_is_not_blank() {
        for content in [
            json!("ok"),
            json!(" \n"),
            json!(["", {"text": " "}]),
            json!([{"type": "image"}, {"text": "done"}]),
            json!([{"type": "tool_reference", "tool_name": "Read"}]),
            json!([{"type": "document"}]),
            json!({"exit": 0}),
            json!(null),
        ] {
            assert_eq!(
                read_result_has_text(&content),
                !read_result_text(&content).trim().is_empty(),
                "{content}"
            );
        }
    }

    #[test]
    fn read_and_outline_with_thinking_dont_show_thinking_part_without_text() {
        use AgentMessageRole::Assistant;
        let mut reply = text_message(1, Assistant, "answer");
        reply.parts.extend([
            thinking("", source(Assistant)),
            thinking(" \n", source(Assistant)),
            thinking("weigh it", source(Assistant)),
        ]);
        let transcript = transcript(vec![reply]);
        let with_thinking = ProtocolOptions {
            thinking: true,
            ..options()
        };

        let read = read(&transcript, None, with_thinking);
        let outline = format_outline(&resolved("session.jsonl"), &transcript, with_thinking);

        assert!(read.contains("| answer\n| thinking: weigh it\n"), "{read}");
        assert_eq!(read.matches("thinking:").count(), 1, "{read}");
        assert!(
            outline.contains(" | answer thinking: weigh it\n"),
            "{outline}"
        );
    }

    /// A run of hidden messages does not have a body to truncate. The budget
    /// omits m5, too short to truncate, first; ten characters less omits the
    /// run too.
    #[test]
    fn hidden_record_past_budget_is_omitted_and_continued() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "question"),
            text_message(2, Assistant, "answer"),
            message(
                3,
                Assistant,
                vec![shell_call("Bash", "cargo test", source(Assistant))],
            ),
            message(4, User, vec![tool_result(Some(json!("ok")), source(User))]),
            text_message(5, Assistant, &"y".repeat(TRUNCATION_FLOOR_CHARS)),
        ]);
        let unbudgeted = read(
            &transcript,
            None,
            ProtocolOptions {
                budget: None,
                ..options()
            },
        );
        let without_m5 = read(
            &transcript,
            None,
            with_budget(unbudgeted.chars().count() - 10),
        );
        assert!(without_m5.contains("\nm3..m4 hidden "), "{without_m5}");
        let budget = without_m5.chars().count() - 10;

        let output = read(&transcript, None, with_budget(budget));

        assert!(output.chars().count() <= budget, "{output}");
        assert!(
            output.starts_with(&format!(
                "protocol agent-read cut=tail chars={budget}{} policy=text over-budget=m3..m5{}\n",
                full_atom_printing(&unbudgeted),
                tz_now()
            )),
            "{output}"
        );
        assert!(
            output.contains(
                ":m3..m5 tools=false tool-results=false thinking=false subagents=false\n"
            ),
            "{output}"
        );
        assert!(output.contains("| answer\n"), "{output}");
        assert!(!output.contains("hidden"), "{output}");
    }

    /// m1 hides nine calls, nine results and nine thinking parts. The header's
    /// totals, not m1's record, decide whether m2 fits. m2 is shorter than
    /// its floor, so the selection keeps it whole or omits it: an estimate
    /// without the totals would keep it, and the over-budget step would then
    /// truncate it under `cut=body`.
    #[test]
    fn message_header_totals_push_past_budget_is_omitted_whole() {
        use AgentMessageRole::Assistant;
        let mut reply = text_message(1, Assistant, "short answer");
        for _ in 0..9 {
            reply.parts.extend([
                shell_call("Bash", "cargo test", source(Assistant)),
                tool_result(Some(json!("ok")), source(Assistant)),
                thinking("weigh it", source(Assistant)),
            ]);
        }
        let transcript = transcript(vec![reply, text_message(2, Assistant, &"x".repeat(150))]);
        let unbudgeted = read(
            &transcript,
            None,
            ProtocolOptions {
                budget: None,
                ..options()
            },
        );
        let budget = unbudgeted.chars().count() - 40;

        let output = read(
            &transcript,
            None,
            ProtocolOptions {
                budget: Some(budget),
                ..options()
            },
        );

        assert!(
            unbudgeted.contains(" hidden-tools=9 hidden-tool-results=9 hidden-thinking=9\n"),
            "{unbudgeted}"
        );
        assert!(output.chars().count() <= budget, "{output}");
        assert!(
            output.starts_with("protocol agent-read cut=tail "),
            "{output}"
        );
        assert!(output.contains(" over-budget=m2 "), "{output}");
        assert!(output.contains("| short answer\n"), "{output}");
        assert!(!output.contains(OVER_BUDGET_MARKER), "{output}");
    }

    /// From 15:40 to 15:45 UTC on 2026-10-14, both included.
    fn window_from_15_40_to_15_45() -> TimeFilter {
        let at = |utc: &str| {
            chrono::DateTime::parse_from_rfc3339(utc)
                .unwrap()
                .with_timezone(&Zone::System)
        };
        TimeFilter {
            after: Some(at("2026-10-14T15:40:00Z")),
            before: Some(at("2026-10-14T15:45:00Z")),
        }
    }

    /// The header's `policy=` and `messages-in-window=`, not the messages'
    /// records, decide whether m2 fits. m2 is shorter than its floor, so it
    /// cannot be truncated.
    #[test]
    fn message_window_count_pushes_past_budget_is_omitted_whole() {
        use AgentMessageRole::Assistant;
        let at = "2026-10-14T15:42:00Z";
        let transcript = transcript(vec![
            text_message_at(1, Assistant, "short answer", at),
            text_message_at(2, Assistant, &"x".repeat(150), at),
        ]);
        let windowed = |budget| ProtocolOptions {
            budget,
            window: window_from_15_40_to_15_45(),
            ..options()
        };
        let unbudgeted = read(&transcript, None, windowed(None));
        let budget = unbudgeted.chars().count() - 10;

        let output = read(&transcript, None, windowed(Some(budget)));

        assert!(
            unbudgeted.starts_with(&format!(
                "protocol agent-read cut=none chars=none policy=text over-budget=none{} messages-in-window=2\n",
                tz_at(at)
            )),
            "{unbudgeted}"
        );
        assert!(output.chars().count() <= budget, "{output}");
        assert!(output.contains(" over-budget=m2 "), "{output}");
        assert!(output.contains("| short answer\n"), "{output}");
        assert!(!output.contains(OVER_BUDGET_MARKER), "{output}");
    }

    /// Part of a truncated message's `over-budget` record.
    const OVER_BUDGET_MARKER: &str = " over-budget lines=";

    fn is_over_budget_record(line: &str) -> bool {
        !line.starts_with('|') && line.contains(OVER_BUDGET_MARKER)
    }

    /// The characters each truncated content of `output` keeps: the content
    /// lines between a message's first record and its `over-budget` record,
    /// joined by line breaks. The lines below its call records count too,
    /// across a `day` record between them.
    fn kept_chars_of_truncations(output: &str) -> Vec<usize> {
        let mut kept = Vec::new();
        let mut content: Vec<&str> = Vec::new();
        let mut message = None;
        for line in output.lines() {
            if is_over_budget_record(line) {
                kept.push(content.join("\n").chars().count());
            } else if let Some(text) = line.strip_prefix("| ").or((line == "|").then_some("")) {
                content.push(text);
            } else if !line.starts_with("day ") {
                let address = line.split_whitespace().next().unwrap_or_default();
                let record_message = address.split('.').next();
                if record_message != message || !address.contains('.') {
                    content.clear();
                }
                message = record_message;
            }
        }
        kept
    }

    #[test]
    fn oversized_message_is_truncated_so_messages_after_it_fit() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "question one"),
            text_message(2, Assistant, &"long output line\n".repeat(200)),
            text_message(3, User, "question two"),
            text_message(4, Assistant, "answer two"),
            text_message(5, User, "question three"),
        ]);
        let budget = 1_000;
        let unbudgeted = read(
            &transcript,
            None,
            ProtocolOptions {
                budget: None,
                ..options()
            },
        );

        let output = read(&transcript, None, with_budget(budget));

        assert!(output.chars().count() <= budget, "{output}");
        assert!(output.chars().count() > budget - 40, "{output}");
        assert!(
            output.starts_with(&format!(
                "protocol agent-read cut=body chars=1000{} policy=text over-budget=none{}\n",
                full_atom_printing(&unbudgeted),
                tz_now()
            )),
            "{output}"
        );
        assert!(output.contains("| long output line\n"), "{output}");
        assert!(output.contains(OVER_BUDGET_MARKER), "{output}");
        assert!(output.contains("| question three\n"), "{output}");
    }

    #[test]
    fn truncated_body_keeps_its_start_and_messages_that_dont_fit_are_omitted() {
        use AgentMessageRole::{Assistant, User};
        let mut messages = vec![
            text_message(1, User, "question"),
            text_message(2, Assistant, &"y".repeat(3_000)),
        ];
        messages.extend((3..=30).map(|ordinal| text_message(ordinal, User, "a short follow-up")));
        let transcript = transcript(messages);

        let output = read(&transcript, None, with_budget(1_200));

        assert!(output.chars().count() <= 1_200, "{output}");
        assert!(
            output.starts_with("protocol agent-read cut=body+tail "),
            "{output}"
        );
        assert!(
            kept_chars_of_truncations(&output)[0] >= TRUNCATION_FLOOR_CHARS,
            "{output}"
        );
        assert!(output.contains("\nm3 user\n"), "{output}");
        assert!(output.contains("continue read refs="), "{output}");
        assert!(!output.contains("\nm30 "), "{output}");
    }

    #[test]
    fn truncated_body_of_many_short_lines_keeps_its_floor_next_to_one_line_body() {
        use AgentMessageRole::Assistant;
        let transcript = transcript(vec![
            text_message(1, Assistant, &"a\n".repeat(1_000)),
            text_message(2, Assistant, &"b".repeat(3_000)),
        ]);

        let output = read(&transcript, None, with_budget(1_100));

        let kept = kept_chars_of_truncations(&output);
        assert!(output.chars().count() <= 1_100, "{output}");
        assert_eq!(kept.len(), 2, "{output}");
        // A truncation ending on a line break shows one character fewer.
        assert!(kept[0] + 1 >= TRUNCATION_FLOOR_CHARS, "{output}");
        assert!(kept[1] >= TRUNCATION_FLOOR_CHARS, "{output}");
    }

    /// Both bodies may be truncated. m1, the shorter, fits its share whole,
    /// and m2 receives the room m1 leaves.
    #[test]
    fn body_under_its_share_shows_whole_and_leaves_rest_to_longer_one() {
        use AgentMessageRole::Assistant;
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![
            text_message(1, Assistant, &"c".repeat(400)),
            text_message(2, Assistant, &"d".repeat(3_000)),
        ]);
        let index = TranscriptIndex::of(&transcript);
        let mut entries = shown_entries(&resolved, &transcript, &index);
        let selected = [0, 1];
        let render = |entries: &[ReadEntry<'_>], selected: &[usize], _cut: &str, _| {
            written(entries, selected)
        };
        for entry in &mut entries {
            if let ReadEntry::Message { rendered, .. } = entry {
                rendered.truncation = Some(Truncation::empty());
            }
        }
        let room = 1_200;
        let empty_content = "|\n".len();
        let budget = render(&entries, &selected, "", RecordSize::Full)
            .chars()
            .count()
            + room
            - 2 * empty_content;

        fit_bodies(
            &mut entries,
            &selected,
            &BTreeSet::from([0, 1]),
            budget,
            &render,
            "",
        );

        let is_truncated = |entry: &ReadEntry<'_>| matches!(entry, ReadEntry::Message { rendered, .. } if rendered.truncation.is_some());
        let output = render(&entries, &selected, "", RecordSize::Full);
        assert!(!is_truncated(&entries[0]), "{output}");
        assert!(is_truncated(&entries[1]), "{output}");
        assert!(output.chars().count() <= budget, "{output}");
        assert!(output.chars().count() > budget - 10, "{output}");
    }

    #[test]
    fn two_oversized_messages_of_one_length_share_room_equally() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, Assistant, &"a".repeat(3_000)),
            text_message(2, User, "a short question"),
            text_message(3, Assistant, &"b".repeat(3_000)),
        ]);

        let output = read(&transcript, None, with_budget(1_500));

        let kept = kept_chars_of_truncations(&output);
        assert!(output.chars().count() <= 1_500, "{output}");
        assert!(output.contains("| a short question\n"), "{output}");
        assert_eq!(kept.len(), 2, "{output}");
        assert!(kept[0].abs_diff(kept[1]) <= 1, "{output}");
    }

    #[test]
    fn read_with_hit_omits_oversized_neighbour_whole() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "the hit question"),
            text_message(2, Assistant, &"z".repeat(3_000)),
            text_message(3, User, "after"),
        ]);

        let output = format_read(
            &[ReadRequest {
                resolved: &resolved("session.jsonl"),
                transcript: &transcript,
                range: None,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            Some(ProtocolHit {
                subagent: None,
                conversation_full_ref: None,
                range: MessageRange::single(1),
            }),
            None,
            with_budget(600),
        )
        .unwrap();

        assert!(output.contains(" over-budget=m2..m3"), "{output}");
        assert!(output.contains("| the hit question\n"), "{output}");
        assert!(!output.contains(OVER_BUDGET_MARKER), "{output}");
    }

    /// m3 has no time and m6 falls after the window: both are outside it.
    #[test]
    fn windowed_read_reports_only_hidden_parts_inside_window() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message_at(1, User, "Run the tests", "2026-10-14T15:41:00Z"),
            message(
                2,
                Assistant,
                vec![shell_call(
                    "Bash",
                    "cargo test",
                    source_at(Assistant, "2026-10-14T15:41:10Z"),
                )],
            ),
            message(3, User, vec![tool_result(Some(json!("ok")), source(User))]),
            message(
                4,
                Assistant,
                vec![shell_call(
                    "Bash",
                    "cargo build",
                    source_at(Assistant, "2026-10-14T15:41:20Z"),
                )],
            ),
            text_message_at(5, Assistant, "Both pass", "2026-10-14T15:41:30Z"),
            message(
                6,
                Assistant,
                vec![shell_call(
                    "Bash",
                    "git push",
                    source_at(Assistant, "2026-10-14T15:50:00Z"),
                )],
            ),
        ]);

        let output = read(
            &transcript,
            None,
            ProtocolOptions {
                window: window_from_15_40_to_15_45(),
                ..options()
            },
        );

        let records = records(&output);
        let at = |utc| record_time(utc, utc);
        assert!(
            records[0].ends_with(&format!(
                " over-budget=none{} messages-in-window=4 hidden-tools=2",
                tz_at("2026-10-14T15:41:00Z")
            )),
            "{output}"
        );
        assert_eq!(
            records[2..],
            [
                day_record("2026-10-14T15:41:00Z"),
                format!("m1 user{}", at("2026-10-14T15:41:00Z")),
                format!("m2 hidden{} tools=1", at("2026-10-14T15:41:10Z")),
                format!("m4 hidden{} tools=1", at("2026-10-14T15:41:20Z")),
                format!("m5{}", at("2026-10-14T15:41:30Z")),
            ],
            "{output}"
        );
    }

    #[test]
    fn hit_inside_hidden_run_keeps_run() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, &"long question ".repeat(50)),
            message(
                2,
                Assistant,
                vec![shell_call("Bash", "cargo test", source(Assistant))],
            ),
            message(3, User, vec![tool_result(Some(json!("ok")), source(User))]),
            text_message(4, Assistant, &"long answer ".repeat(50)),
        ]);

        let read_with_hit = |budget| {
            format_read(
                &[ReadRequest {
                    resolved: &resolved("session.jsonl"),
                    transcript: &transcript,
                    range: None,
                    subagent: None,
                    call: None,
                    shortened_to: None,
                    context_around_calls: None,
                }],
                Some(ProtocolHit {
                    subagent: None,
                    conversation_full_ref: None,
                    range: MessageRange::single(3),
                }),
                None,
                ProtocolOptions {
                    budget,
                    ..options()
                },
            )
            .unwrap()
        };

        let output = read_with_hit(Some(400));

        assert!(
            output.starts_with(&format!(
                "protocol agent-read cut=head+hit+tail chars=400{} policy=text over-budget=m1,m4{} hidden-tools=1 hidden-tool-results=1\n",
                full_atom_printing(&read_with_hit(None)),
                tz_now()
            )),
            "{output}"
        );
        assert!(
            output.contains("\nm2..m3 hidden tools=1 tool-results=1\n"),
            "{output}"
        );
    }

    #[test]
    fn hidden_subagent_message_counts_once_and_its_calls_stay_out_of_tools_count() {
        use AgentMessageRole::{Assistant, User};
        let mut subagent = text_message(2, Assistant, "The sub-agent checks the cache.");
        subagent.parent_tool_use_id = Some("agent-abcdef".to_owned());
        subagent
            .parts
            .push(shell_call("Grep", "rg stale_cache", source(Assistant)));
        let transcript = transcript(vec![
            text_message(1, User, "question"),
            subagent,
            text_message(3, Assistant, "answer"),
        ]);

        let default = read(&transcript, None, options());
        let with_subagents = read(
            &transcript,
            None,
            ProtocolOptions {
                subagents: true,
                ..options()
            },
        );

        assert!(
            default.starts_with(&format!(
                "protocol agent-read cut=none chars=6000 policy=text over-budget=none{} hidden-subagent-messages=1\n",
                tz_now()
            )),
            "{default}"
        );
        assert!(
            default.contains("\nm2 hidden subagent-messages=1\n"),
            "{default}"
        );
        assert!(
            with_subagents.starts_with(&format!(
                "protocol agent-read cut=none chars=6000 policy=text+subagents over-budget=none{} hidden-tools=1\n",
                tz_now()
            )),
            "{with_subagents}"
        );
    }

    #[test]
    fn one_message_read_shows_every_line_of_each_command() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![
                    shell_call("Bash", "cd src\ncargo test", source(Assistant)),
                    shell_call("Bash", "cargo clippy", source(Assistant)),
                ],
            ),
            text_message(2, User, "thanks"),
        ]);
        let with_tools = ProtocolOptions {
            tools: true,
            ..options()
        };

        let one = read(&transcript, Some(MessageRange::single(1)), with_tools);
        let several = read(
            &transcript,
            Some(MessageRange { start: 1, end: 2 }),
            with_tools,
        );

        assert!(
            one.contains("\nm1.1\n| Bash: cd src\n|   cargo test\nm1.2\n| Bash: cargo clippy\n"),
            "{one}"
        );
        assert!(
            several.contains("\nm1.1\n| Bash: cd src (+1 line)\n"),
            "{several}"
        );
    }

    fn read_tails(requests: &[ReadRequest<'_>], tail: usize, options: ProtocolOptions) -> String {
        let tail = NonZeroUsize::new(tail).unwrap();
        format_read_with_warnings(
            requests,
            ReadPriority::Tail(tail),
            None,
            options,
            &[],
            written_at(),
        )
        .unwrap()
    }

    fn read_tail(
        transcript: &AgentTranscript,
        range: Option<MessageRange>,
        tail: usize,
        options: ProtocolOptions,
    ) -> String {
        read_tails(
            &[ReadRequest {
                resolved: &resolved("session.jsonl"),
                transcript,
                range,
                subagent: None,
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            tail,
            options,
        )
    }

    /// Replies m1 to m`count`, each at least `chars` long, one a minute from
    /// 15:41 UTC on 2026-10-14.
    fn timed_replies(count: usize, chars: usize) -> AgentTranscript {
        transcript(
            (1..=count)
                .map(|ordinal| {
                    let text = format!("reply {ordinal} ");
                    text_message_at(
                        ordinal,
                        AgentMessageRole::Assistant,
                        &text.repeat(chars.div_ceil(text.len())),
                        &format!("2026-10-14T15:{:02}:00Z", 40 + ordinal),
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn tail_doesnt_count_hidden_messages() {
        let session = session_with_a_tool_run();

        let last = read_tail(&session, None, 1, options());
        let two = read_tail(&session, None, 2, options());
        let every_flag = read_tail(&session, None, 2, every_flag());

        assert_eq!(addresses(&last), ["m6"], "{last}");
        assert_eq!(addresses(&two), ["m1", "m2..m5", "m6"], "{two}");
        assert!(two.contains("\nm2..m5 hidden "), "{two}");
        assert_eq!(addresses(&every_flag), ["m5", "m6"], "{every_flag}");
    }

    #[test]
    fn tail_holds_hidden_messages_after_its_last_shown_message() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "Run the tests"),
            text_message(2, Assistant, "Running them now."),
            message(
                3,
                Assistant,
                vec![shell_call("Bash", "cargo test", source(Assistant))],
            ),
            message(4, User, vec![tool_result(Some(json!("ok")), source(User))]),
        ]);

        let output = read_tail(&transcript, None, 1, options());

        assert_eq!(addresses(&output), ["m2", "m3..m4"], "{output}");
        assert!(
            output.contains("\nm3..m4 hidden tools=1 tool-results=1\n"),
            "{output}"
        );
    }

    #[test]
    fn tail_longer_than_session_holds_whole_session() {
        let session = session_with_a_tool_run();

        assert_eq!(
            read_tail(&session, None, 50, options()),
            read(&session, None, options())
        );
    }

    #[test]
    fn tail_of_range_holds_last_messages_of_range() {
        let output = read_tail(
            &timed_replies(6, 10),
            Some(MessageRange { start: 2, end: 4 }),
            2,
            options(),
        );

        assert_eq!(addresses(&output), ["m3", "m4"], "{output}");
    }

    /// m6 at 15:46 falls after the window; the header counts the window's
    /// five messages, not the tail's two.
    #[test]
    fn tail_inside_window_holds_last_messages_inside_it() {
        let output = read_tail(
            &timed_replies(6, 10),
            None,
            2,
            ProtocolOptions {
                window: window_from_15_40_to_15_45(),
                ..options()
            },
        );

        assert_eq!(addresses(&output), ["m4", "m5"], "{output}");
        assert!(
            output
                .lines()
                .next()
                .unwrap()
                .contains(" messages-in-window=5"),
            "{output}"
        );
    }

    #[test]
    fn budget_keeps_end_of_tail_and_continues_with_its_start() {
        let replies = timed_replies(5, 200);
        let unbudgeted = read_tail(
            &replies,
            None,
            5,
            ProtocolOptions {
                budget: None,
                ..options()
            },
        );
        let budget = unbudgeted.chars().count() * 3 / 5;

        let output = read_tail(
            &replies,
            None,
            5,
            ProtocolOptions {
                budget: Some(budget),
                ..options()
            },
        );

        assert!(output.chars().count() <= budget, "{output}");
        assert!(
            output.starts_with(&format!(
                "protocol agent-read cut=head chars={budget}{} policy=text over-budget=m1..m3{}\n",
                full_atom_printing(&unbudgeted),
                tz_at("2026-10-14T15:44:00Z")
            )),
            "{output}"
        );
        assert_eq!(addresses(&output), ["m4", "m5"], "{output}");
        assert!(
            output.contains(
                ":m1..m3 tools=false tool-results=false thinking=false subagents=false\n"
            ),
            "{output}"
        );
    }

    #[test]
    fn tail_truncates_oversized_last_message_to_fit_ones_before_it() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "run the tests"),
            text_message(2, User, "and show the output"),
            text_message(3, Assistant, &"test output line\n".repeat(200)),
        ]);

        let unbudgeted = read_tail(
            &transcript,
            None,
            3,
            ProtocolOptions {
                budget: None,
                ..options()
            },
        );

        let output = read_tail(&transcript, None, 3, with_budget(1_000));

        assert!(output.chars().count() <= 1_000, "{output}");
        assert!(
            output.starts_with(&format!(
                "protocol agent-read cut=body chars=1000{} policy=text over-budget=none{}\n",
                full_atom_printing(&unbudgeted),
                tz_now()
            )),
            "{output}"
        );
        assert!(output.contains("| run the tests\n"), "{output}");
        assert!(output.contains("| and show the output\n"), "{output}");
        assert!(output.contains(OVER_BUDGET_MARKER), "{output}");
    }

    /// At the smallest budget that keeps a message, m2 truncated to its
    /// floor leaves no room for m1. m1 alone would fit a smaller budget.
    #[test]
    fn tight_budget_keeps_tails_last_message_rather_than_earlier_one() {
        use AgentMessageRole::Assistant;
        let transcript = transcript(vec![
            text_message(1, Assistant, "short reply"),
            text_message(2, Assistant, &"x".repeat(500)),
        ]);

        let (budget, output) = (200..1_000)
            .map(|budget| (budget, read_tail(&transcript, None, 2, with_budget(budget))))
            .find(|(_, output)| !addresses(output).is_empty())
            .unwrap();

        assert!(output.chars().count() <= budget, "{output}");
        assert_eq!(addresses(&output), ["m2"], "{output}");
        assert!(output.contains(OVER_BUDGET_MARKER), "{output}");
        assert!(!output.contains("short reply"), "{output}");
    }

    #[test]
    fn tail_holds_end_of_each_ref() {
        let (first, second) = (timed_replies(3, 10), timed_replies(3, 10));
        let (first_ref, second_ref) = (resolved("first.jsonl"), resolved("second.jsonl"));
        let requests = [
            whole_session_request(&first_ref, &first),
            whole_session_request(&second_ref, &second),
        ];

        let output = read_tails(&requests, 1, options());

        let records = records(&output);
        let third_reply = format!(
            "m3{}",
            record_time("2026-10-14T15:43:00Z", "2026-10-14T15:43:00Z")
        );
        assert!(records[1].starts_with("conversation "), "{output}");
        assert_eq!(records[2], day_record("2026-10-14T15:43:00Z"), "{output}");
        assert_eq!(records[3], third_reply, "{output}");
        assert!(records[4].starts_with("conversation "), "{output}");
        assert_eq!(records[5], day_record("2026-10-14T15:43:00Z"), "{output}");
        assert_eq!(records[6], third_reply, "{output}");
        assert_eq!(records.len(), 7, "{output}");
    }

    #[test]
    fn budget_takes_from_each_refs_end_in_turn() {
        let (first, second) = (timed_replies(3, 200), timed_replies(3, 200));
        let (first_ref, second_ref) = (resolved("first.jsonl"), resolved("second.jsonl"));
        let requests = [
            whole_session_request(&first_ref, &first),
            whole_session_request(&second_ref, &second),
        ];
        let unbudgeted = read_tails(
            &requests,
            3,
            ProtocolOptions {
                budget: None,
                ..options()
            },
        );
        let budget = unbudgeted.chars().count() * 2 / 3;

        let output = read_tails(
            &requests,
            3,
            ProtocolOptions {
                budget: Some(budget),
                ..options()
            },
        );

        assert!(output.chars().count() <= budget, "{output}");
        let mut messages_per_ref: Vec<Vec<&str>> = Vec::new();
        for record in records(&output) {
            if record.starts_with("conversation ") {
                messages_per_ref.push(Vec::new());
            } else if let Some(&address) = addresses(record).first() {
                messages_per_ref.last_mut().unwrap().push(address);
            }
        }
        assert_eq!(messages_per_ref.len(), 2, "{output}");
        for messages in &messages_per_ref {
            assert_eq!(messages.last(), Some(&"m3"), "{output}");
        }
        assert!(
            messages_per_ref[0]
                .len()
                .abs_diff(messages_per_ref[1].len())
                <= 1,
            "{output}"
        );
        assert!(output.contains("continue read "), "{output}");
    }

    #[test]
    fn tail_budget_keeps_each_requests_last_entry_before_any_second_last() {
        let order = TailOrder::new(&[3, 3]);

        assert_eq!(order.kept_first(), [5, 2, 4, 1, 3, 0]);
        assert_eq!(order.position_kept_last(&[1, 2, 4, 5]), Some(0));
        assert_eq!(order.position_kept_last(&[]), None);
    }

    /// The first ref holds m2..m5 of [`session_with_a_tool_run`]: default
    /// flags hide them. The second shows m1 and m6.
    #[test]
    fn each_conversation_whose_messages_are_all_hidden_ends_with_its_own_read_record() {
        let transcript = session_with_a_tool_run();
        let (first_ref, second_ref) = (resolved("first.jsonl"), resolved("second.jsonl"));
        let requests = [
            ReadRequest {
                range: Some(MessageRange { start: 2, end: 5 }),
                ..whole_session_request(&first_ref, &transcript)
            },
            whole_session_request(&second_ref, &transcript),
        ];

        let output = format_read(&requests, None, None, options()).unwrap();

        let records = records(&output);
        let first_conversation_records = records
            .iter()
            .skip(1)
            .take_while(|record| !record.contains(&second_ref.reference.canonical()))
            .collect::<Vec<_>>();
        assert_eq!(
            first_conversation_records.last().unwrap().to_string(),
            format!(
                "read ref={}:m2..m5 tools=true tool-results=true thinking=true subagents=false",
                first_ref.reference.canonical()
            ),
            "{output}"
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record.starts_with("read "))
                .count(),
            1,
            "{output}"
        );
    }

    /// m2 to m5 hold calls, results and thinking alone; the read leaves m4
    /// out.
    #[test]
    fn read_of_hidden_messages_with_gap_names_each_run_in_its_read_record() {
        let transcript = session_with_a_tool_run();
        let resolved = resolved("session.jsonl");
        let messages = |start, end| ReadRequest {
            range: Some(MessageRange { start, end }),
            ..whole_session_request(&resolved, &transcript)
        };

        let output = format_read(&[messages(2, 3), messages(5, 5)], None, None, options()).unwrap();

        let reference = resolved.reference.canonical();
        assert!(
            output.ends_with(&format!(
                "\nread refs={reference}:m2..m3,{reference}:m5 tools=true tool-results=true thinking=false subagents=false\n"
            )),
            "{output}"
        );
    }

    /// The output of `read_with_budget` at the smallest budget it fits
    /// without being cut short.
    fn at_smallest_fitting_budget(read_with_budget: impl Fn(usize) -> String) -> String {
        (1..4_000)
            .map(read_with_budget)
            .find(|output| output.ends_with('\n'))
            .unwrap()
    }

    fn hit_on(message: usize) -> Option<ProtocolHit> {
        Some(ProtocolHit {
            subagent: None,
            conversation_full_ref: None,
            range: MessageRange::single(message),
        })
    }

    /// The budget keeps the hit, m1, and omits m2 to m5: the scout's launch,
    /// its messages and the message sent to it, hidden without `--tools` and
    /// `--subagents`, then its report and the reply. A read with `--tools`
    /// keeps `tools=true`.
    #[test]
    fn continue_read_record_repeats_the_reads_flags() {
        let transcript = session_with_a_scout();
        let resolved = resolved("session.jsonl");
        let request = whole_session_request(&resolved, &transcript);
        let continue_record = |flags: ProtocolOptions| {
            let output = at_smallest_fitting_budget(|budget| {
                let requests = std::slice::from_ref(&request);
                let options = ProtocolOptions {
                    budget: Some(budget),
                    ..flags
                };
                format_read(requests, hit_on(1), None, options).unwrap()
            });
            assert!(output.contains("\nm1 user\n"), "{output}");
            output
                .lines()
                .find(|line| line.starts_with("continue read "))
                .unwrap_or_else(|| panic!("{output}"))
                .to_owned()
        };

        let without_flags = continue_record(options());
        let with_tools = continue_record(ProtocolOptions {
            tools: true,
            ..options()
        });

        let reference = resolved.reference.canonical();
        assert_eq!(
            without_flags,
            format!(
                "continue read refs={reference}:m2..m5 tools=false tool-results=false thinking=false subagents=false"
            )
        );
        assert_eq!(
            with_tools,
            format!(
                "continue read refs={reference}:m2..m5 tools=true tool-results=false thinking=false subagents=false"
            )
        );
    }

    /// The read of the scout keeps the hit, its launch m2, and omits its
    /// text, its call and result, and its report m4; m3 is not the scout's.
    /// Longer texts make omitting them shorter than showing them.
    #[test]
    fn sub_agent_reads_continue_read_names_its_omitted_messages_alone_with_subagents() {
        let mut transcript = session_with_a_scout();
        for index in [2, 6] {
            if let AgentMessagePart::Text { text, .. } = &mut transcript.messages[index].parts[0] {
                *text = text.repeat(8);
            }
        }
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            subagent: Some(1),
            ..whole_session_request(&resolved, &transcript)
        };

        let output = at_smallest_fitting_budget(|budget| {
            let requests = std::slice::from_ref(&request);
            format_read(requests, hit_on(2), None, with_budget(budget)).unwrap()
        });

        let reference = resolved.reference.canonical();
        assert!(
            output.contains("\nm2 hidden launches=s1 tools=1\n"),
            "{output}"
        );
        assert!(
            output.ends_with(&format!(
                "\ncontinue read refs={reference}:s1:m1..m3,{reference}:m4 tools=false tool-results=false thinking=false subagents=true\n"
            )),
            "{output}"
        );
    }

    fn whole_session_request<'a>(
        resolved: &'a ResolvedConversation,
        transcript: &'a AgentTranscript,
    ) -> ReadRequest<'a> {
        ReadRequest {
            resolved,
            transcript,
            range: None,
            subagent: None,
            call: None,
            shortened_to: None,
            context_around_calls: None,
        }
    }

    #[test]
    fn short_outline_emits_one_line_per_message() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "one"),
            text_message(2, AgentMessageRole::Assistant, "two"),
        ]);
        let output = format_outline(&resolved, &transcript, options());

        assert!(output.contains("\nm1 user chars=3 | one\n"), "{output}");
        assert!(output.contains("\nm2 chars=3 | two\n"), "{output}");
        assert!(!output.contains("seg "));
    }

    #[test]
    fn long_outline_emits_deterministic_segments() {
        let resolved = resolved("session.jsonl");
        let transcript = transcript(
            (1..=21)
                .map(|index| {
                    text_message(index, AgentMessageRole::User, &format!("message {index}"))
                })
                .collect(),
        );
        let output = format_outline(&resolved, &transcript, options());

        assert!(output.contains("\nseg m1..m10 chars=91 | message 1 / message 10\n"));
        assert!(output.contains("\nseg m11..m20 chars=100 | message 11 / message 20\n"));
        assert!(output.contains("\nseg m21 chars=10 | message 21 / message 21\n"));
        assert!(!output.contains("summary"));
    }

    fn segment<'a>(output: &'a str, range: &str) -> &'a str {
        output
            .lines()
            .find(|line| line.starts_with(&format!("seg {range} ")))
            .unwrap_or_else(|| panic!("no segment {range}: {output}"))
    }

    /// The fifth message is the earliest and the seventh the latest; neither
    /// is at an end of the segment.
    #[test]
    fn outline_segment_shows_first_and_last_time_of_its_messages() {
        let resolved = resolved("session.jsonl");
        let minutes = [35, 33, 34, 36, 31, 37, 40, 38, 39, 38];
        let timed = minutes.iter().enumerate().map(|(index, minute)| {
            text_message_at(
                index + 1,
                AgentMessageRole::User,
                &format!("message {}", index + 1),
                &format!("2026-10-14T15:{minute}:00Z"),
            )
        });
        let untimed = (11..=21).map(|ordinal| {
            text_message(
                ordinal,
                AgentMessageRole::User,
                &format!("message {ordinal}"),
            )
        });
        let transcript = transcript(timed.chain(untimed).collect());

        let output = format_outline(&resolved, &transcript, options());

        assert!(
            segment(&output, "m1..m10").contains(&format!(
                " at={} to={} | ",
                local_time("2026-10-14T15:31:00Z"),
                local_time("2026-10-14T15:40:00Z")
            )),
            "{output}"
        );
        assert!(!segment(&output, "m11..m20").contains(" at="), "{output}");
    }

    /// `count` messages written a minute apart from 2026-10-14T00:00Z, each
    /// long enough to fill a snippet.
    fn long_session(count: usize) -> AgentTranscript {
        let start = chrono::DateTime::parse_from_rfc3339("2026-10-14T00:00:00Z").unwrap();
        transcript(
            (1..=count)
                .map(|ordinal| {
                    let role = if ordinal % 2 == 1 {
                        AgentMessageRole::User
                    } else {
                        AgentMessageRole::Assistant
                    };
                    let written = start + chrono::Duration::minutes(ordinal as i64 - 1);
                    text_message_at(
                        ordinal,
                        role,
                        &format!("message {ordinal} {}", "padding ".repeat(12)),
                        &written.to_rfc3339(),
                    )
                })
                .collect(),
        )
    }

    fn with_budget(budget: usize) -> ProtocolOptions {
        ProtocolOptions {
            budget: Some(budget),
            ..options()
        }
    }

    #[test]
    fn long_outline_spans_session_at_each_budget() {
        let resolved = resolved("session.jsonl");
        let transcript = long_session(2_000);
        let session = format!(
            " messages=2000 at={} to={}",
            local_time("2026-10-14T00:00:00Z"),
            local_time("2026-10-15T09:19:00Z")
        );

        for budget in [1_500, 3_000, 6_000, 20_000] {
            let output = format_outline(&resolved, &transcript, with_budget(budget));

            let header = output.lines().next().unwrap();
            assert!(
                header.starts_with("protocol agent-outline cut=none "),
                "{budget}: {header}"
            );
            assert!(header.contains(&session), "{budget}: {header}");
            let last = output.lines().last().unwrap();
            assert!(
                last.starts_with("seg m") && last.contains("..m2000 "),
                "{budget}: {output}"
            );
            assert!(output.chars().count() <= budget, "{budget}: {output}");
        }
    }

    #[test]
    fn long_outline_uses_smallest_segment_size_that_fits() {
        let resolved = resolved("session.jsonl");
        let transcript = long_session(2_000);
        let budget = 6_000;
        let output = format_outline(&resolved, &transcript, with_budget(budget));
        let index = TranscriptIndex::of(&transcript);
        let messages = whole_session_outline(&resolved, &transcript, &index, with_budget(budget));
        let record_chars = |size| {
            messages
                .records(size)
                .iter()
                .map(|record| record.line.chars().count())
                .sum::<usize>()
        };
        let size = output
            .lines()
            .find_map(|line| line.strip_prefix("seg m1..m"))
            .and_then(|rest| rest.split_once(' '))
            .map(|(last, _)| last.parse::<usize>().unwrap())
            .unwrap_or_else(|| panic!("no first segment: {output}"));
        let unsegmented = output.chars().count() - record_chars(size);

        assert!(size > OUTLINE_MIN_SEGMENT_SIZE, "{output}");
        for smaller in OUTLINE_MIN_SEGMENT_SIZE..size {
            assert!(
                unsegmented + record_chars(smaller) > budget,
                "segments of {smaller} fit: {output}"
            );
        }
    }

    #[test]
    fn budget_too_small_for_one_segment_continues_with_whole_session() {
        let resolved = resolved("session.jsonl");
        let transcript = long_session(2_000);

        let output = format_outline(&resolved, &transcript, with_budget(400));

        let header = output.lines().next().unwrap();
        assert!(
            header.starts_with("protocol agent-outline cut=tail "),
            "{output}"
        );
        assert!(header.contains(" messages=2000 at="), "{output}");
        assert!(header.contains(" over-budget-records=1 "), "{output}");
        assert!(!output.contains("\nseg "), "{output}");
        assert!(
            output.ends_with(&format!(
                "continue read refs={}:m1..m2000 tools=false tool-results=false thinking=false subagents=false\n",
                resolved.reference.canonical()
            )),
            "{output}"
        );
        assert!(output.chars().count() <= 400, "{output}");
    }

    fn skipped_warning() -> AgentWarning {
        AgentWarning::skipped(Some("ch_000000000000"), "padding ".repeat(60))
    }

    fn whole_session_outline<'a>(
        resolved: &'a ResolvedConversation,
        transcript: &'a AgentTranscript,
        index: &'a TranscriptIndex<'a>,
        options: ProtocolOptions,
    ) -> OutlineMessages<'a> {
        let request = whole_session_request(resolved, transcript);
        OutlineMessages::new(
            &request,
            transcript.messages.iter().collect(),
            index,
            &MessageOptions::of(&request, options),
            written_at(),
        )
    }

    /// [`format_outline_with_warnings`] of the whole of `transcript`.
    fn outline_with_warnings(
        resolved: &ResolvedConversation,
        transcript: &AgentTranscript,
        options: ProtocolOptions,
        warnings: &[AgentWarning],
    ) -> String {
        format_outline_with_warnings(
            &whole_session_request(resolved, transcript),
            None,
            options,
            warnings,
            written_at(),
        )
        .unwrap()
    }

    /// The budget holds the warning and the segment's length again, less
    /// than a header and a conversation record.
    #[test]
    fn warning_beside_segment_too_long_for_budget_prints_whole_in_its_place() {
        let resolved = resolved("session.jsonl");
        let transcript = long_session(2_000);
        let index = TranscriptIndex::of(&transcript);
        let one_segment = whole_session_outline(&resolved, &transcript, &index, options())
            .records(2_000)
            .remove(0)
            .line;
        let warning = crate::agent::diagnostic::format_warning(&skipped_warning());
        let budget = one_segment.chars().count() + warning.chars().count() + 150;

        let output = outline_with_warnings(
            &resolved,
            &transcript,
            with_budget(budget),
            &[skipped_warning()],
        );

        let header = output.lines().next().unwrap();
        assert!(output.chars().count() <= budget, "{output}");
        assert!(
            header.starts_with("protocol agent-outline cut=tail "),
            "{output}"
        );
        assert!(
            header.ends_with(" over-budget-records=1 warnings=1 warning-records=1"),
            "{output}"
        );
        assert!(one_segment.starts_with("seg m1..m2000 "), "{one_segment}");
        assert!(!output.contains(&one_segment), "{output}");
        assert!(output.ends_with(&warning), "{output}");
    }

    /// Below the smallest budget a read fits, the read is cut short and
    /// reports `budget-too-small`.
    #[test]
    fn every_budget_read_fits_holds_its_warning_whole_and_smallest_omits_every_message() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, &"x".repeat(300)),
            text_message(2, Assistant, "answer"),
        ]);
        let warning = crate::agent::diagnostic::format_warning(&skipped_warning());
        let read_with_warning = |budget| {
            format_read_with_warnings(
                &[whole_session_request(
                    &resolved("session.jsonl"),
                    &transcript,
                )],
                ReadPriority::Start,
                None,
                with_budget(budget),
                &[skipped_warning()],
                written_at(),
            )
            .unwrap()
        };

        let fitting = (1..1_200)
            .map(|budget| (budget, read_with_warning(budget)))
            .filter(|(_, output)| output.ends_with('\n'))
            .collect::<Vec<_>>();

        let (smallest, smallest_output) = fitting.first().unwrap();
        assert!(*smallest > warning.chars().count(), "{smallest_output}");
        assert!(!smallest_output.contains("| x"), "{smallest_output}");
        assert!(
            smallest_output.contains("\ncontinue read "),
            "{smallest_output}"
        );
        for (budget, output) in &fitting {
            assert!(output.chars().count() <= *budget, "{budget}: {output}");
            assert!(output.ends_with(&warning), "{budget}: {output}");
        }
    }

    #[test]
    fn outline_at_each_budget_is_cut_short_or_ends_with_its_warnings() {
        let resolved = resolved("session.jsonl");
        let transcript = long_session(24);
        let warnings = warnings_of_two_kinds();
        let unbudgeted = ProtocolOptions {
            budget: None,
            ..options()
        };
        let roomy = outline_with_warnings(&resolved, &transcript, unbudgeted, &warnings)
            .chars()
            .count()
            + 10;

        assert_each_budget_cuts_short_or_ends_with_warnings(roomy, &warnings, |budget| {
            outline_with_warnings(&resolved, &transcript, with_budget(budget), &warnings)
        });
    }

    /// 24 messages print in segments, 8 one record each.
    #[test]
    fn truncated_outline_names_budget_printing_unbudgeted_outline() {
        let resolved = resolved("session.jsonl");
        let warnings = warnings_of_two_kinds();
        let mut cuts = BTreeSet::new();
        for (transcript, warnings) in [
            (long_session(24), &warnings[..]),
            (long_session(24), &[][..]),
            (long_session(8), &warnings[..]),
        ] {
            let outline_at = |budget| {
                let options = ProtocolOptions {
                    budget,
                    ..options()
                };
                outline_with_warnings(&resolved, &transcript, options, warnings)
            };
            let budgets =
                |unbudgeted: usize| (100..unbudgeted).step_by(19).chain([unbudgeted + 10]);
            cuts.extend(cuts_checking_full(budgets, outline_at));
        }

        assert_eq!(
            cuts,
            BTreeSet::from(["none".to_owned(), "tail".to_owned()]),
            "each cut= an outline prints"
        );
    }

    #[test]
    fn read_at_each_budget_is_cut_short_or_ends_with_its_warnings() {
        let resolved = resolved("session.jsonl");
        let transcript = long_session(24);
        let warnings = warnings_of_two_kinds();
        let read_with_warnings = |options| {
            format_read_with_warnings(
                &[whole_session_request(&resolved, &transcript)],
                ReadPriority::Start,
                None,
                options,
                &warnings,
                written_at(),
            )
            .unwrap()
        };
        let unbudgeted = ProtocolOptions {
            budget: None,
            ..options()
        };
        let roomy = read_with_warnings(unbudgeted).chars().count() + 10;

        assert_each_budget_cuts_short_or_ends_with_warnings(roomy, &warnings, |budget| {
            read_with_warnings(with_budget(budget))
        });
    }

    #[test]
    fn roomy_outline_shows_its_warning() {
        let resolved = resolved("session.jsonl");
        let transcript = long_session(2_000);

        let output = outline_with_warnings(
            &resolved,
            &transcript,
            with_budget(20_000),
            &[skipped_warning()],
        );

        let header = output.lines().next().unwrap();
        assert!(
            header.starts_with("protocol agent-outline cut=none "),
            "{output}"
        );
        assert!(
            header.ends_with(" warnings=1 warning-records=1"),
            "{output}"
        );
        assert!(
            output.contains("\nprotocol agent-warning kind=skipped "),
            "{output}"
        );
    }

    /// Two warnings of one kind for two refs print as one record.
    #[test]
    fn truncated_outline_counts_its_warning_records_as_other_headers_do() {
        let resolved = resolved("session.jsonl");
        let warnings = [
            AgentWarning::skipped(Some("ch_000000000001"), "empty transcript"),
            AgentWarning::skipped(Some("ch_000000000002"), "empty transcript"),
        ];

        let output =
            outline_with_warnings(&resolved, &long_session(2_000), with_budget(400), &warnings);

        let header = output.lines().next().unwrap();
        assert!(
            header.starts_with("protocol agent-outline cut=tail "),
            "{output}"
        );
        assert!(
            header.ends_with(" warnings=2 warning-records=1"),
            "{output}"
        );
    }

    fn call_with_id(
        id: &str,
        name: &str,
        command: &str,
        source: AgentPartSource,
    ) -> AgentMessagePart {
        AgentMessagePart::ToolUse {
            id: id.to_owned(),
            name: name.to_owned(),
            tool: Tool::Shell,
            input: json!({"command": command}),
            source,
        }
    }

    fn result_for(id: &str, content: &str, source: AgentPartSource) -> AgentMessagePart {
        AgentMessagePart::ToolResult {
            tool_use_id: id.to_owned(),
            content: Some(json!(content)),
            source,
        }
    }

    fn records_after_conversation(output: &str) -> Vec<&str> {
        records(output).split_off(2)
    }

    #[test]
    fn record_names_what_produced_its_message_when_that_is_not_agent() {
        use AgentMessageRole::{Assistant, User};
        let mut report = text_message(4, User, "Agent \"review\" handed back its report");
        report.is_report = true;
        let transcript = transcript(vec![
            text_message(1, User, "Run the tests"),
            message(
                2,
                Assistant,
                vec![call_with_id("a", "Bash", "cargo test", source(Assistant))],
            ),
            message(3, User, vec![result_for("a", "ok", source(User))]),
            report,
            message(
                5,
                User,
                vec![result_for("gone", "stale output", source(User))],
            ),
            text_message(6, Assistant, "All pass."),
        ]);

        let output = read(&transcript, None, every_flag());

        assert_eq!(
            records_after_conversation(&output),
            [
                "m1 user",
                "m2.1 result=m3",
                "m3 call=m2.1",
                "m4 report",
                "m5 result",
                "m6"
            ],
            "{output}"
        );
    }

    /// A shell command the user ran: the call and its result in one user
    /// message.
    #[test]
    fn users_shell_command_read_with_tools_shows_user() {
        use AgentMessageRole::User;
        let transcript = transcript(vec![message(
            1,
            User,
            vec![
                call_with_id("a", "bash", "true", source(User)),
                result_for("a", "done", source(User)),
            ],
        )]);

        let output = read(
            &transcript,
            None,
            ProtocolOptions {
                tools: true,
                ..options()
            },
        );

        assert_eq!(
            records_after_conversation(&output),
            ["m1 user hidden-tool-results=1", "m1.1"],
            "{output}"
        );
    }

    fn subagent_message(
        ordinal: usize,
        role: AgentMessageRole,
        parts: Vec<AgentMessagePart>,
        label: &str,
        launch_call: &str,
    ) -> AgentMessage {
        use crate::agent::transcript::SubagentOrigin;
        use crate::log_entry::SubagentIdentity;
        AgentMessage {
            parent_tool_use_id: Some(label.to_owned()),
            subagent: Some(std::sync::Arc::new(SubagentOrigin {
                label: label.to_owned(),
                transcript: None,
                launch_call: Some(launch_call.to_owned()),
                identity: SubagentIdentity {
                    agent_id: Some(format!("{label}-id")),
                    ..SubagentIdentity::default()
                },
            })),
            ..message(ordinal, role, parts)
        }
    }

    fn agent_call(id: &str, description: &str, agent_type: &str) -> AgentMessagePart {
        AgentMessagePart::ToolUse {
            id: id.to_owned(),
            name: "Agent".to_owned(),
            tool: Tool::Agent,
            input: json!({"description": description, "subagent_type": agent_type}),
            source: source(AgentMessageRole::Assistant),
        }
    }

    /// m2 launches the sub-agent `scout`. Its messages are m3 to m5; m6 sends
    /// to it, and m7 carries its report.
    fn session_with_a_scout() -> AgentTranscript {
        use crate::history::task_notification::ReportSender;
        use AgentMessageRole::{Assistant, User};
        let mut report = text_message(7, User, "Agent \"scout\" handed back its report");
        report.is_report = true;
        report.report_has_text = true;
        report.report_sender = ReportSender {
            task_id: None,
            launch_call: Some("toolu_scout".to_owned()),
        };
        transcript(vec![
            text_message(1, User, "Survey the repo"),
            message(
                2,
                Assistant,
                vec![agent_call("toolu_scout", "scout", "Explore")],
            ),
            subagent_message(
                3,
                Assistant,
                vec![AgentMessagePart::Text {
                    text: "Reading the tree.".to_owned(),
                    source: source(Assistant),
                }],
                "Explore",
                "toolu_scout",
            ),
            subagent_message(
                4,
                Assistant,
                vec![call_with_id("toolu_ls", "Bash", "ls", source(Assistant))],
                "Explore",
                "toolu_scout",
            ),
            subagent_message(
                5,
                User,
                vec![result_for("toolu_ls", "a.rs", source(User))],
                "Explore",
                "toolu_scout",
            ),
            message(
                6,
                Assistant,
                vec![AgentMessagePart::ToolUse {
                    id: "toolu_message".to_owned(),
                    name: "SendMessage".to_owned(),
                    tool: Tool::AgentMessage,
                    input: json!({"recipient": "Explore-id", "message": "status?"}),
                    source: source(Assistant),
                }],
            ),
            report,
            text_message(8, Assistant, "Done."),
        ])
    }

    const SCOUT_LEGEND: &str =
        "subagent s1 type=Explore launch=m2 span=s1:m1..m3 report=m4 : scout";

    #[test]
    fn read_names_each_subagent_in_legend_and_in_its_records_addresses() {
        let output = read(&session_with_a_scout(), None, every_flag());

        assert_eq!(
            records_after_conversation(&output),
            [
                SCOUT_LEGEND,
                "m1 user",
                "m2.1 launches=s1",
                "s1:m1",
                "s1:m2.1 result=s1:m3",
                "s1:m3 call=s1:m2.1",
                "m3.1 target=s1",
                "m4 report from=s1",
                "m5",
            ],
            "{output}"
        );
    }

    #[test]
    fn sub_agent_keeps_its_handle_in_read_of_part_of_session() {
        let output = read(
            &session_with_a_scout(),
            Some(MessageRange { start: 4, end: 8 }),
            every_flag(),
        );

        assert!(output.contains(&format!("\n{SCOUT_LEGEND}\n")), "{output}");
        assert!(output.contains("\ns1:m2.1 result=s1:m3\n"), "{output}");
    }

    fn read_subagent(transcript: &AgentTranscript, handle: Handle) -> Result<String> {
        format_read(
            &[ReadRequest {
                resolved: &resolved("session.jsonl"),
                transcript,
                range: None,
                subagent: Some(handle),
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            every_flag(),
        )
    }

    #[test]
    fn read_of_sub_agent_shows_its_launch_its_messages_and_its_report() {
        let output = read_subagent(&session_with_a_scout(), 1).unwrap();

        assert_eq!(
            records_after_conversation(&output),
            [
                SCOUT_LEGEND,
                "m2.1 launches=s1",
                "s1:m1",
                "s1:m2.1 result=s1:m3",
                "s1:m3 call=s1:m2.1",
                "m4 report from=s1",
            ],
            "{output}"
        );
    }

    #[test]
    fn read_of_sub_agent_shows_its_messages_without_subagents_flag() {
        let output = format_read(
            &[ReadRequest {
                resolved: &resolved("session.jsonl"),
                transcript: &session_with_a_scout(),
                range: None,
                subagent: Some(1),
                call: None,
                shortened_to: None,
                context_around_calls: None,
            }],
            None,
            None,
            options(),
        )
        .unwrap();

        assert!(output.contains(" policy=text+subagents "), "{output}");
        assert!(
            output.contains("\ns1:m1\n| Reading the tree.\n"),
            "{output}"
        );
    }

    #[test]
    fn read_of_unknown_sub_agent_is_not_found() {
        let error = read_subagent(&session_with_a_scout(), 2).unwrap_err();

        assert!(
            matches!(
                &error,
                crate::error::AppError::Agent(AgentError {
                    kind: AgentErrorKind::NotFound,
                    ..
                })
            ),
            "{error}"
        );
    }

    /// Without `--tools`, m2's launching call and m3's message are hidden.
    #[test]
    fn hidden_run_names_sub_agents_its_calls_launch_and_send_to() {
        let output = read(&session_with_a_scout(), None, options());

        assert!(
            output.contains("\nm2 hidden launches=s1 tools=1\n"),
            "{output}"
        );
        assert!(
            output.contains("\nm3 hidden target=s1 tools=1\n"),
            "{output}"
        );
    }

    /// Without `--tools` and `--subagents`, m2 to m3 and the scout's
    /// messages between them are hidden: the session's m2, the scout's m1 to
    /// m3, and the session's m3.
    #[test]
    fn hidden_run_ends_where_owner_of_its_messages_changes() {
        let output = read(&session_with_a_scout(), None, options());

        assert_eq!(
            records_after_conversation(&output),
            [
                SCOUT_LEGEND,
                "m1 user",
                "m2 hidden launches=s1 tools=1",
                "s1:m1..m3 hidden subagent-messages=3",
                "m3 hidden target=s1 tools=1",
                "m4 report from=s1",
                "m5",
            ],
            "{output}"
        );
    }

    /// Ordinals 3 to 5 are the sub-agent's text, call and result.
    #[test]
    fn read_whose_messages_are_all_hidden_ends_with_read_that_shows_them() {
        let output = read(
            &session_with_a_scout(),
            Some(MessageRange { start: 3, end: 5 }),
            options(),
        );

        assert!(
            output.ends_with(&format!(
                "\ns1:m1..m3 hidden subagent-messages=3\nread ref={}:s1:m1..m3 tools=true tool-results=true thinking=false subagents=true\n",
                resolved("session.jsonl").reference.canonical()
            )),
            "{output}"
        );
    }

    /// The sub-agent `scout` launches `checker` from its own message, m4.
    #[test]
    fn sub_agent_launched_by_another_names_it_in_its_legend() {
        use AgentMessageRole::Assistant;
        let mut transcript = session_with_a_scout();
        transcript.messages[3]
            .parts
            .push(agent_call("toolu_checker", "checker", "Plan"));
        transcript.messages.push(subagent_message(
            9,
            Assistant,
            vec![AgentMessagePart::Text {
                text: "Checking.".to_owned(),
                source: source(Assistant),
            }],
            "Plan",
            "toolu_checker",
        ));

        let output = read(&transcript, None, every_flag());

        assert!(
            output.contains("\nsubagent s2 type=Plan launch=s1:m2 span=s2:m1 in=s1 : checker\n"),
            "{output}"
        );
        assert!(output.contains("\ns1:m2.2 launches=s2\n"), "{output}");
        assert!(output.contains("\ns2:m1\n"), "{output}");
    }

    /// m2 launches `scout`, in the background when `in_background`; m3 is
    /// its reply, and m4 is the result of m2's call: in the foreground, the
    /// reply again.
    fn session_with_an_agent_calls_result(in_background: bool) -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let mut launch = agent_call("toolu_scout", "scout", "Explore");
        if let AgentMessagePart::ToolUse { input, .. } = &mut launch {
            input["run_in_background"] = json!(in_background);
        }
        let result = if in_background {
            "Running in the background"
        } else {
            "The tree holds src."
        };
        transcript(vec![
            text_message(1, User, "Survey the repo"),
            message(2, Assistant, vec![launch]),
            subagent_message(
                3,
                Assistant,
                vec![AgentMessagePart::Text {
                    text: "The tree holds src.".to_owned(),
                    source: source(Assistant),
                }],
                "Explore",
                "toolu_scout",
            ),
            message(
                4,
                User,
                vec![result_for("toolu_scout", result, source(User))],
            ),
        ])
    }

    #[test]
    fn foreground_agent_calls_result_is_its_sub_agents_report() {
        let output = read(
            &session_with_an_agent_calls_result(false),
            None,
            every_flag(),
        );

        assert_eq!(
            records_after_conversation(&output),
            [
                "subagent s1 type=Explore launch=m2 span=s1:m1 report=m3 : scout",
                "m1 user",
                "m2.1 launches=s1 result=m3",
                "s1:m1",
                "m3 from=s1 call=m2.1",
            ],
            "{output}"
        );
    }

    #[test]
    fn background_agent_calls_result_doesnt_name_its_sub_agent() {
        let output = read(
            &session_with_an_agent_calls_result(true),
            None,
            every_flag(),
        );

        assert!(
            output.contains("\nsubagent s1 type=Explore launch=m2 span=s1:m1 : scout\n"),
            "{output}"
        );
        assert!(output.contains("\nm3 call=m2.1\n"), "{output}");
    }

    /// The session's m6 notes that the scout finished, after its report in
    /// m4.
    #[test]
    fn finish_notice_names_its_sub_agent_and_stays_out_of_legends_reports() {
        use crate::history::task_notification::ReportSender;
        let mut transcript = session_with_a_scout();
        let mut notice = text_message(9, AgentMessageRole::User, "Agent \"scout\" finished");
        notice.is_report = true;
        notice.report_sender = ReportSender {
            task_id: None,
            launch_call: Some("toolu_scout".to_owned()),
        };
        transcript.messages.push(notice);

        let output = read(&transcript, None, every_flag());

        assert!(output.contains(&format!("\n{SCOUT_LEGEND}\n")), "{output}");
        assert!(output.contains("\nm6 report from=s1\n"), "{output}");
    }

    fn spawn_call(id: &str) -> AgentMessagePart {
        AgentMessagePart::ToolUse {
            id: id.to_owned(),
            name: "spawn_agent".to_owned(),
            tool: Tool::Agent,
            input: json!({"description": "scout"}),
            source: source(AgentMessageRole::Assistant),
        }
    }

    /// Message `ordinal` of the Codex thread `thread` at the agent path
    /// `/root/scout`, launched by the call `launch_call`, holding `text`.
    fn codex_scout_message(
        ordinal: usize,
        text: &str,
        thread: &str,
        launch_call: &str,
    ) -> AgentMessage {
        use crate::agent::transcript::SubagentOrigin;
        use crate::log_entry::SubagentIdentity;
        AgentMessage {
            parent_tool_use_id: Some(thread.to_owned()),
            subagent: Some(std::sync::Arc::new(SubagentOrigin {
                label: thread.to_owned(),
                transcript: None,
                launch_call: Some(launch_call.to_owned()),
                identity: SubagentIdentity {
                    agent_path: Some("/root/scout".to_owned()),
                    ..SubagentIdentity::default()
                },
            })),
            ..text_message(ordinal, AgentMessageRole::Assistant, text)
        }
    }

    /// Message `ordinal`, a report a Codex sub-agent at `/root/scout`
    /// handed back.
    fn codex_scout_report(ordinal: usize) -> AgentMessage {
        use crate::history::task_notification::ReportSender;
        let mut report = text_message(
            ordinal,
            AgentMessageRole::User,
            "Agent \"scout\" handed back its report",
        );
        report.is_report = true;
        report.report_has_text = true;
        report.report_sender = ReportSender {
            task_id: Some("/root/scout".to_owned()),
            launch_call: None,
        };
        report
    }

    /// m2.1 launches `alpha` and m2.2 `beta`; beta writes m3 before alpha
    /// writes m4.
    #[test]
    fn handles_follow_order_of_calls_launching_sub_agents() {
        use AgentMessageRole::{Assistant, User};
        let text = |text: &str| {
            vec![AgentMessagePart::Text {
                text: text.to_owned(),
                source: source(Assistant),
            }]
        };
        let transcript = transcript(vec![
            text_message(1, User, "Survey the repo"),
            message(
                2,
                Assistant,
                vec![
                    agent_call("toolu_alpha", "alpha", "Explore"),
                    agent_call("toolu_beta", "beta", "Explore"),
                ],
            ),
            subagent_message(3, Assistant, text("beta reads"), "beta", "toolu_beta"),
            subagent_message(4, Assistant, text("alpha reads"), "alpha", "toolu_alpha"),
        ]);

        let output = read(&transcript, None, every_flag());

        let records = records_after_conversation(&output);
        assert_eq!(
            records[..2],
            [
                "subagent s1 type=Explore launch=m2 span=s1:m1 : alpha",
                "subagent s2 type=Explore launch=m2 span=s2:m1 : beta",
            ],
            "{output}"
        );
        assert!(records.contains(&"m2.1 launches=s1"), "{output}");
        assert!(records.contains(&"m2.2 launches=s2"), "{output}");
    }

    /// m2.1 launches `alpha` and m2.2 `ghost`, whose call fails in m3
    /// without a message of its own; m4.1 launches `beta`, which writes its
    /// message before alpha writes its own. `launch` makes the call with an
    /// id, and `written` a message of the sub-agent that call launched.
    fn session_with_a_launch_without_messages(
        launch: impl Fn(&str) -> AgentMessagePart,
        written: impl Fn(usize, &str) -> AgentMessage,
    ) -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(vec![
            text_message(1, User, "Survey the repo"),
            message(2, Assistant, vec![launch("alpha"), launch("ghost")]),
            message(
                3,
                User,
                vec![result_for(
                    "ghost",
                    "agent path already exists",
                    source(User),
                )],
            ),
            message(4, Assistant, vec![launch("beta")]),
            written(5, "beta"),
            written(6, "alpha"),
        ])
    }

    fn claude_session_with_a_launch_without_messages() -> AgentTranscript {
        session_with_a_launch_without_messages(
            |id| agent_call(id, id, "Explore"),
            |ordinal, id| {
                let text = AgentMessagePart::Text {
                    text: format!("{id} reads"),
                    source: source(AgentMessageRole::Assistant),
                };
                subagent_message(ordinal, AgentMessageRole::Assistant, vec![text], id, id)
            },
        )
    }

    fn codex_session_with_a_launch_without_messages() -> AgentTranscript {
        let spawn = |id: &str| AgentMessagePart::ToolUse {
            id: id.to_owned(),
            name: "spawn_agent".to_owned(),
            tool: Tool::Agent,
            input: json!({"description": id}),
            source: source(AgentMessageRole::Assistant),
        };
        session_with_a_launch_without_messages(spawn, |ordinal, id| {
            codex_scout_message(ordinal, "Reading.", &format!("thread-{id}"), id)
        })
    }

    #[test]
    fn launch_without_messages_holds_handle_in_launch_order() {
        for (transcript, alpha, beta) in [
            (
                claude_session_with_a_launch_without_messages(),
                "subagent s1 type=Explore launch=m2 span=s1:m1 : alpha",
                "subagent s3 type=Explore launch=m4 span=s3:m1 : beta",
            ),
            (
                codex_session_with_a_launch_without_messages(),
                "subagent s1 launch=m2 span=s1:m1 : scout",
                "subagent s3 launch=m4 span=s3:m1 : scout",
            ),
        ] {
            let output = read(&transcript, None, every_flag());

            let records = records_after_conversation(&output);
            assert_eq!(records[..2], [alpha, beta], "{output}");
            for record in [
                "m2.1 launches=s1",
                "m2.2 launches=s2 result=m3",
                "m4.1 launches=s3",
                "s3:m1",
                "s1:m1",
            ] {
                assert!(
                    records.contains(&record),
                    "the read shows {record}: {output}"
                );
            }
        }
    }

    #[test]
    fn read_of_launch_without_messages_shows_its_legend_launch_and_result() {
        for (transcript, legend) in [
            (
                claude_session_with_a_launch_without_messages(),
                "subagent s2 type=Explore launch=m2 : ghost",
            ),
            (
                codex_session_with_a_launch_without_messages(),
                "subagent s2 launch=m2 : ghost",
            ),
        ] {
            let output = read_subagent(&transcript, 2).unwrap();

            assert_eq!(
                records_after_conversation(&output),
                [
                    legend,
                    "m2.1 launches=s1",
                    "m2.2 launches=s2 result=m3",
                    "m3 call=m2.2",
                ],
                "{output}"
            );
        }
    }

    /// m2.1 launches `ghost`, which never writes, before m3.1 launches the
    /// first sub-agent the transcript links to its call.
    #[test]
    fn launch_without_messages_before_first_linked_launch_doesnt_hold_a_handle() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "Survey the repo"),
            message(2, Assistant, vec![agent_call("ghost", "ghost", "Explore")]),
            message(3, Assistant, vec![agent_call("alpha", "alpha", "Explore")]),
            subagent_message(
                4,
                Assistant,
                vec![AgentMessagePart::Text {
                    text: "alpha reads".to_owned(),
                    source: source(Assistant),
                }],
                "alpha",
                "alpha",
            ),
        ]);

        let output = read(&transcript, None, every_flag());

        let records = records_after_conversation(&output);
        assert_eq!(
            records[0], "subagent s1 type=Explore launch=m3 span=s1:m1 : alpha",
            "{output}"
        );
        assert!(records.contains(&"m2.1"), "{output}");
        assert!(records.contains(&"m3.1 launches=s1"), "{output}");
    }

    /// m2.1 launches the fork `forked`; its transcript opens with a copy of
    /// m2, whose call carries m2.1's id.
    #[test]
    fn fork_links_to_first_call_with_its_id_and_copy_launches_nothing() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "Fix the review findings"),
            message(2, Assistant, vec![agent_call("fork", "forked", "fork")]),
            subagent_message(
                3,
                Assistant,
                vec![agent_call("fork", "forked", "fork")],
                "forked",
                "fork",
            ),
        ]);

        let output = read(&transcript, None, every_flag());

        let records = records_after_conversation(&output);
        assert_eq!(
            records[..2],
            [
                "subagent s1 type=fork launch=m2 span=s1:m1 : forked",
                "m1 user",
            ],
            "{output}"
        );
        assert!(records.contains(&"m2.1 launches=s1"), "{output}");
        assert!(records.contains(&"s1:m1.1"), "{output}");
    }

    /// m2 launches the scout, m3 sends to it, and m4 is the scout's first
    /// message.
    #[test]
    fn call_sending_to_sub_agent_before_its_first_message_names_it() {
        use AgentMessageRole::{Assistant, User};
        let send = AgentMessagePart::ToolUse {
            id: "toolu_message".to_owned(),
            name: "SendMessage".to_owned(),
            tool: Tool::AgentMessage,
            input: json!({"recipient": "Explore-id", "message": "Start with src."}),
            source: source(Assistant),
        };
        let transcript = transcript(vec![
            text_message(1, User, "Survey the repo"),
            message(
                2,
                Assistant,
                vec![agent_call("toolu_scout", "scout", "Explore")],
            ),
            message(3, Assistant, vec![send]),
            subagent_message(
                4,
                Assistant,
                vec![AgentMessagePart::Text {
                    text: "Reading the tree.".to_owned(),
                    source: source(Assistant),
                }],
                "Explore",
                "toolu_scout",
            ),
        ]);

        let shown = read(&transcript, None, every_flag());
        let hidden = read(&transcript, None, options());

        assert!(shown.contains("\nm3.1 target=s1\n"), "{shown}");
        assert!(
            hidden.contains("\nm2..m3 hidden launches=s1 target=s1 tools=2\n"),
            "{hidden}"
        );
    }

    /// m2 spawns `/root/scout`, and its thread writes m3; m4 sends it more
    /// work by its thread id, as Codex's `send_input` does.
    #[test]
    fn call_sending_to_codex_thread_id_names_its_sub_agent() {
        use AgentMessageRole::{Assistant, User};
        let send_input = AgentMessagePart::ToolUse {
            id: "call_input".to_owned(),
            name: "send_input".to_owned(),
            tool: Tool::AgentMessage,
            input: json!({"recipient": "thread-scout", "message": "Read the tests too."}),
            source: source(Assistant),
        };
        let transcript = transcript(vec![
            text_message(1, User, "Survey the repo"),
            message(2, Assistant, vec![spawn_call("call_scout")]),
            codex_scout_message(3, "Reading the tree.", "thread-scout", "call_scout"),
            message(4, Assistant, vec![send_input]),
        ]);

        let output = read(&transcript, None, every_flag());

        assert!(output.contains("\nm3.1 target=s1\n"), "{output}");
    }

    /// m2 and m5 spawn `/root/scout`: the first thread writes m3 and
    /// reports in m4, the second writes m6 and reports in m7.
    #[test]
    fn report_from_task_path_spawned_again_names_later_sub_agent() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "Survey the repo twice"),
            message(2, Assistant, vec![spawn_call("call_first")]),
            codex_scout_message(3, "First pass.", "thread-first", "call_first"),
            codex_scout_report(4),
            message(5, Assistant, vec![spawn_call("call_second")]),
            codex_scout_message(6, "Second pass.", "thread-second", "call_second"),
            codex_scout_report(7),
        ]);

        let output = read(&transcript, None, every_flag());
        let second = read_subagent(&transcript, 2).unwrap();

        let records = records_after_conversation(&output);
        assert_eq!(
            records[..2],
            [
                "subagent s1 launch=m2 span=s1:m1 report=m3 : scout",
                "subagent s2 launch=m4 span=s2:m1 report=m5 : scout",
            ],
            "{output}"
        );
        assert!(
            records
                .iter()
                .any(|record| record.starts_with("m5 report from=s2")),
            "{output}"
        );
        assert_eq!(addresses(&second), ["m4.1", "s2:m1", "m5"], "{second}");
    }

    /// The ordinals `reference`, such as `m1..m1`, names in `transcript`.
    fn ordinals_of_ref(transcript: &AgentTranscript, reference: &str) -> MessageRange {
        crate::agent::address::MessageAddresses::of_transcript(transcript)
            .resolve(crate::agent::refs::parse_messages(reference).unwrap())
            .unwrap()
            .range
    }

    /// alpha writes between the session's own m1 and m2, and once more in
    /// `grown`.
    #[test]
    fn own_numbers_stay_with_subagents_shown_or_grown() {
        use AgentMessageRole::User;
        let before = transcript(vec![
            text_message(1, User, "first"),
            subagent_text_message(2, "alpha", "alpha one"),
            text_message(3, User, "second"),
        ]);
        let grown = transcript(vec![
            text_message(1, User, "first"),
            subagent_text_message(2, "alpha", "alpha one"),
            subagent_text_message(3, "alpha", "alpha two"),
            text_message(4, User, "second"),
        ]);

        for transcript in [&before, &grown] {
            for flags in [options(), every_flag()] {
                let output = read(transcript, None, flags);
                let own = addresses(&output)
                    .into_iter()
                    .filter(|address| !address.contains(':'))
                    .collect::<Vec<_>>();
                assert_eq!(own, ["m1", "m2"], "{output}");
            }
        }
    }

    /// alpha writes between the session's own m1 and m2, and once more
    /// after m2.
    #[test]
    fn outline_header_counts_own_messages_subagents_and_their_messages_apart() {
        use AgentMessageRole::User;
        let with_subagent = transcript(vec![
            text_message(1, User, "first"),
            subagent_text_message(2, "alpha", "alpha one"),
            text_message(3, User, "second"),
            subagent_text_message(4, "alpha", "alpha two"),
        ]);
        let own_alone = transcript(vec![text_message(1, User, "first")]);

        let header = |transcript: &AgentTranscript| {
            format_outline(&resolved("session.jsonl"), transcript, every_flag())
                .lines()
                .next()
                .unwrap()
                .to_owned()
        };

        assert!(
            header(&with_subagent).contains(" messages=2 subagents=1 subagent-messages=2 "),
            "{}",
            header(&with_subagent)
        );
        assert!(
            !header(&own_alone).contains(" subagents=")
                && !header(&own_alone).contains(" subagent-messages="),
            "a session without sub-agents leaves their counts out: {}",
            header(&own_alone)
        );
    }

    /// alpha writes before the session's first message.
    #[test]
    fn first_own_range_reads_subagent_messages_before_it() {
        use AgentMessageRole::User;
        let transcript = transcript(vec![
            subagent_text_message(1, "alpha", "early"),
            text_message(2, User, "first"),
            text_message(3, User, "second"),
        ]);

        let output = read(
            &transcript,
            Some(ordinals_of_ref(&transcript, "m1..m1")),
            every_flag(),
        );

        assert_eq!(addresses(&output), ["s1:m1", "m1"], "{output}");
    }

    /// alpha writes twice between the session's own m1 and m2.
    fn own_message_with_subagent_messages_after_it() -> AgentTranscript {
        use AgentMessageRole::User;
        transcript(vec![
            text_message(1, User, "first line\nsecond line"),
            subagent_text_message(2, "alpha", "alpha one"),
            subagent_text_message(3, "alpha", "alpha two"),
            text_message(4, User, "second"),
        ])
    }

    #[test]
    fn one_own_message_read_shows_subagent_messages_after_it_and_its_anchor() {
        let transcript = own_message_with_subagent_messages_after_it();

        let output = read(
            &transcript,
            Some(ordinals_of_ref(&transcript, "m1")),
            every_flag(),
        );

        assert_eq!(addresses(&output), ["m1", "s1:m1", "s1:m2"], "{output}");
        let anchored = output
            .lines()
            .filter(|line| line.contains(" anchor=ma_"))
            .collect::<Vec<_>>();
        assert!(
            matches!(anchored[..], [record] if record.starts_with("m1 ")),
            "the named message alone carries its anchor: {output}"
        );
    }

    #[test]
    fn lines_and_match_slice_named_own_message_alone_with_subagents_shown() {
        let transcript = own_message_with_subagent_messages_after_it();
        let range = ordinals_of_ref(&transcript, "m1");
        for slice in [
            ReadSlice::Lines(line_range(2, 2)),
            ReadSlice::Match {
                texts: vec!["line".to_owned()],
                context: lines_around(0),
            },
        ] {
            let output = format_read(
                &[ReadRequest {
                    resolved: &resolved("session.jsonl"),
                    transcript: &transcript,
                    range: Some(range),
                    subagent: None,
                    call: None,
                    shortened_to: None,
                    context_around_calls: None,
                }],
                None,
                Some(&slice),
                every_flag(),
            )
            .unwrap();

            assert_eq!(addresses(&output), ["m1"], "{slice:?}: {output}");
        }
    }

    /// The user's shell command, `true` at 15:41:20, and its output at
    /// 15:41:21, in one user message.
    fn users_shell_command() -> AgentTranscript {
        use AgentMessageRole::User;
        transcript(vec![message(
            1,
            User,
            vec![
                call_with_id("a", "bash", "true", source_at(User, "2026-10-14T15:41:20Z")),
                result_for("a", "done", source_at(User, "2026-10-14T15:41:21Z")),
            ],
        )])
    }

    #[test]
    fn result_in_its_calls_message_prints_after_call_with_its_own_time() {
        let output = read(&users_shell_command(), None, every_flag());

        let at = |utc: &str| record_time(utc, utc);
        assert_eq!(
            records_after_conversation(&output)[1..],
            [
                format!(
                    "m1 user{}",
                    record_time("2026-10-14T15:41:20Z", "2026-10-14T15:41:21Z")
                ),
                format!("m1.1{}", at("2026-10-14T15:41:20Z")),
                format!("m1.1 result{}", at("2026-10-14T15:41:21Z")),
            ],
            "{output}"
        );
        assert!(
            output.ends_with(&format!(
                "| bash: true\nm1.1 result{}\n| done\n",
                at("2026-10-14T15:41:21Z")
            )),
            "{output}"
        );
    }

    #[test]
    fn result_in_its_calls_message_shows_with_tool_results_alone_and_names_its_tool() {
        let output = read(
            &users_shell_command(),
            None,
            ProtocolOptions {
                tool_results: true,
                ..options()
            },
        );

        let at = |utc: &str| record_time(utc, utc);
        assert_eq!(
            records_after_conversation(&output)[1..],
            [
                format!(
                    "m1 user{} hidden-tools=bash",
                    record_time("2026-10-14T15:41:20Z", "2026-10-14T15:41:21Z")
                ),
                format!("m1.1 result{} tool=bash", at("2026-10-14T15:41:21Z")),
            ],
            "{output}"
        );
    }

    #[test]
    fn each_result_in_its_calls_message_prints_after_its_own_call() {
        use AgentMessageRole::Assistant;
        let mut reply = text_message(1, Assistant, "I'll check both.");
        reply.parts.extend([
            call_with_id("a", "Bash", "git status", source(Assistant)),
            result_for("a", "clean", source(Assistant)),
            call_with_id("b", "Bash", "git log -1", source(Assistant)),
            result_for("b", "abc123 Fix the reader", source(Assistant)),
        ]);
        let transcript = transcript(vec![reply]);

        let output = read(&transcript, None, every_flag());

        assert!(
            output.ends_with(concat!(
                "\nm1\n",
                "| I'll check both.\n",
                "m1.1\n",
                "| Bash: git status\n",
                "m1.1 result\n",
                "| clean\n",
                "m1.2\n",
                "| Bash: git log -1\n",
                "m1.2 result\n",
                "| abc123 Fix the reader\n",
            )),
            "{output}"
        );
    }

    /// m1 holds `intro`, a command of three lines and `cargo build`.
    fn a_command_of_three_lines() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let mut reply = text_message(1, Assistant, "intro");
        reply.parts.extend([
            call_with_id(
                "m",
                "Bash",
                "cd src\ncargo test\ncargo clippy",
                source(Assistant),
            ),
            call_with_id("b", "Bash", "cargo build", source(Assistant)),
        ]);
        transcript(vec![reply, text_message(2, User, "thanks")])
    }

    /// The `over-budget` and `read` records of m1 in `transcript`, read with
    /// `options` over `range`, its content truncated to its first `keep`
    /// characters.
    fn over_budget_records_keeping(
        transcript: &AgentTranscript,
        range: Option<MessageRange>,
        options: ProtocolOptions,
        keep: usize,
    ) -> String {
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            resolved: &resolved,
            transcript,
            range,
            subagent: None,
            call: None,
            shortened_to: None,
            context_around_calls: None,
        };
        let index = TranscriptIndex::of(transcript);
        let message = &transcript.messages[0];
        let rendered = shown_message(
            request.resolved,
            message,
            &index,
            options,
            request.call_lines(
                message,
                named_message_ordinal(std::slice::from_ref(&request)),
            ),
            Zone::System,
        )
        .unwrap();
        let truncation = rendered.truncation_keeping(keep);
        let mut writer = RecordWriter::new(RecordSize::Full, Zone::System);
        writer.enter_conversation(request.resolved, &index.addresses, &[]);
        rendered.write(&HiddenParts::default(), Some(&truncation), &mut writer);
        let output = writer.into_output();
        let lines = output.lines().collect::<Vec<_>>();
        lines[lines.len() - 2..].join("\n")
    }

    #[test]
    fn over_budget_record_names_its_lines_and_read_record_shows_them() {
        let body = (1..=50)
            .map(|line| format!("line {line:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let transcript = transcript(vec![text_message(1, AgentMessageRole::Assistant, &body)]);
        let reference = resolved("session.jsonl").reference.canonical();

        let after_ten_lines = over_budget_records_keeping(&transcript, None, options(), 80);
        let inside_the_eleventh = over_budget_records_keeping(&transcript, None, options(), 83);

        let expected = format!(
            "m1 over-budget lines=11..50\nread ref={reference}:m1 lines=11..50 tools=false tool-results=false thinking=false subagents=false"
        );
        assert_eq!(after_ten_lines, expected);
        assert_eq!(inside_the_eleventh, expected);
    }

    #[test]
    fn over_budget_record_names_call_records_it_drops_and_its_read_repeats_flags() {
        let reference = resolved("session.jsonl").reference.canonical();

        let records =
            over_budget_records_keeping(&a_command_of_three_lines(), None, every_flag(), 3);

        assert_eq!(
            records,
            format!(
                "m1 over-budget lines=1..5 calls=m1.1..2\nread ref={reference}:m1 lines=1..5 tools=true tool-results=true thinking=true subagents=true"
            )
        );
    }

    /// m1 holds `intro`, an edit whose body is a diff of two lines, and
    /// `cargo build`.
    fn an_edit_of_three_lines() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let mut reply = text_message(1, Assistant, "intro");
        reply.parts.extend([
            edit_with_id("m", source(Assistant)),
            call_with_id("b", "Bash", "cargo build", source(Assistant)),
        ]);
        transcript(vec![reply, text_message(2, User, "thanks")])
    }

    /// An edit of `src/lib.rs` replacing `old line` with `new line`.
    fn edit_with_id(id: &str, source: AgentPartSource) -> AgentMessagePart {
        AgentMessagePart::ToolUse {
            id: id.to_owned(),
            name: "Edit".to_owned(),
            tool: Tool::Edit,
            input: json!({
                "file_path": "src/lib.rs",
                "old_string": "old line",
                "new_string": "new line"
            }),
            source,
        }
    }

    /// A read of several messages shows the first line of a command and the
    /// header of an edit; the one-message read the `read` record names shows
    /// every line of each.
    #[test]
    fn over_budget_record_numbers_lines_as_one_message_read_does() {
        let reference = resolved("session.jsonl").reference.canonical();
        let with_tools = ProtocolOptions {
            tools: true,
            ..options()
        };
        let several = Some(MessageRange { start: 1, end: 2 });
        let flags = "tools=true tool-results=false thinking=false subagents=false";
        for (transcript, first_call) in [
            (a_command_of_three_lines(), "Bash: cd src (+2 lines)"),
            (an_edit_of_three_lines(), "Edit: src/lib.rs (+2 lines)"),
        ] {
            let intro_and_first_call = format!("intro\n{first_call}\n").chars().count();

            let inside_first_call =
                over_budget_records_keeping(&transcript, several, with_tools, 8);
            let inside_second_call = over_budget_records_keeping(
                &transcript,
                several,
                with_tools,
                intro_and_first_call + 3,
            );
            let reread = read_slice(&transcript, ReadSlice::Lines(line_range(5, 5)));

            assert_eq!(
                inside_first_call,
                format!(
                    "m1 over-budget lines=2..5 calls=m1.2\nread ref={reference}:m1 lines=2..5 {flags}"
                ),
                "{first_call}"
            );
            assert_eq!(
                inside_second_call,
                format!("m1 over-budget lines=5..5\nread ref={reference}:m1 lines=5..5 {flags}"),
                "{first_call}"
            );
            assert!(
                reread.ends_with("\nm1.2\n|  5: Bash: cargo build\n"),
                "{reread}"
            );
        }
    }

    /// `--match` in a read of one message matches a line a read of several
    /// messages leaves out of a call, numbered as `--lines` numbers it.
    #[test]
    fn match_in_read_of_one_message_matches_command_line_and_body_line() {
        for (transcript, last_line) in [
            (a_command_of_three_lines(), "cargo clippy"),
            (an_edit_of_three_lines(), "new line"),
        ] {
            let output = read_slice(
                &transcript,
                ReadSlice::Match {
                    texts: vec![last_line.to_owned()],
                    context: lines_around(0),
                },
            );

            assert!(
                output.contains(" matches=1 ") && output.contains("| >4: "),
                "{last_line} is m1's line 4: {output}"
            );
        }
    }

    /// The `over-budget` and `read` records follow the last line the
    /// truncation keeps, below the call record it belongs to.
    #[test]
    fn over_budget_records_follow_last_kept_line_of_call() {
        let transcript = a_command_of_three_lines();
        let with_tools = ProtocolOptions {
            tools: true,
            ..options()
        };
        let resolved = resolved("session.jsonl");
        let index = TranscriptIndex::of(&transcript);
        let rendered = shown_message(
            &resolved,
            &transcript.messages[0],
            &index,
            with_tools,
            CallLines::Collapsed,
            Zone::System,
        )
        .unwrap();
        let truncation = rendered.truncation_keeping(8);
        let mut writer = RecordWriter::measuring(None, &index.addresses, Zone::System);

        rendered.write(&HiddenParts::default(), Some(&truncation), &mut writer);

        let output = writer.into_output();
        assert!(
            output.starts_with(
                "m1\n| intro\nm1.1\n| Ba\nm1 over-budget lines=2..5 calls=m1.2\nread ref="
            ),
            "{output}"
        );
    }

    #[test]
    fn message_showing_calls_alone_counts_its_hidden_thinking() {
        use AgentMessageRole::Assistant;
        let transcript = transcript(vec![message(
            1,
            Assistant,
            vec![
                thinking("check the build first", source(Assistant)),
                call_with_id("b", "Bash", "cargo build", source(Assistant)),
            ],
        )]);

        let output = read(
            &transcript,
            None,
            ProtocolOptions {
                tools: true,
                ..options()
            },
        );

        assert_eq!(
            records_after_conversation(&output),
            ["m1 hidden-thinking=1", "m1.1"],
            "{output}"
        );
        assert!(
            output.ends_with("\nm1.1\n| Bash: cargo build\n"),
            "{output}"
        );
    }

    #[test]
    fn one_message_read_of_message_showing_calls_alone_shows_its_anchor() {
        use AgentMessageRole::Assistant;
        let transcript = transcript(vec![message(
            1,
            Assistant,
            vec![call_with_id("b", "Bash", "cargo build", source(Assistant))],
        )]);
        let with_tools = ProtocolOptions {
            tools: true,
            ..options()
        };

        let one = read(&transcript, Some(MessageRange::single(1)), with_tools);
        let whole = read(&transcript, None, with_tools);

        let records = records_after_conversation(&one);
        assert!(records[0].starts_with("m1 anchor=ma_"), "{one}");
        assert_eq!(records[1..], ["m1.1"], "{one}");
        assert_eq!(records_after_conversation(&whole), ["m1.1"], "{whole}");
    }

    #[test]
    fn each_call_is_record_with_its_own_time_and_message_holding_its_result() {
        use AgentMessageRole::{Assistant, User};
        let at = |second: u32| format!("2026-10-14T15:41:{second:02}Z");
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![
                    AgentMessagePart::Text {
                        text: "I'll write the script and run it.".to_owned(),
                        source: source_at(Assistant, &at(25)),
                    },
                    call_with_id(
                        "w",
                        "Write",
                        "write check.ps1",
                        source_at(Assistant, &at(28)),
                    ),
                    call_with_id(
                        "p",
                        "PowerShell",
                        "pwsh -File check.ps1",
                        source_at(Assistant, &at(30)),
                    ),
                ],
            ),
            message(
                2,
                User,
                vec![result_for("w", "written", source_at(User, &at(29)))],
            ),
            message(
                3,
                User,
                vec![result_for("p", "3 sheets", source_at(User, &at(31)))],
            ),
        ]);

        let output = read(&transcript, None, every_flag());

        let once = |second| record_time(&at(second), &at(second));
        assert_eq!(
            records_after_conversation(&output),
            [
                day_record(&at(25)),
                format!("m1{}", record_time(&at(25), &at(30))),
                format!("m1.1{} result=m2", once(28)),
                format!("m1.2{} result=m3", once(30)),
                format!("m2{} call=m1.1", once(29)),
                format!("m3{} call=m1.2", once(31)),
            ],
            "{output}"
        );
        assert!(
            output.contains(&format!(
                "\nm1.2{} result=m3\n| PowerShell: pwsh -File check.ps1\n",
                once(30)
            )),
            "{output}"
        );
    }

    /// m1 holds a `Read` call, then the `Bash` call whose result is m2.
    fn a_result_of_a_second_call() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(vec![
            message(
                1,
                Assistant,
                vec![
                    call_with_id("r", "Read", "cat notes.md", source(Assistant)),
                    call_with_id("b", "Bash", "cargo test", source(Assistant)),
                ],
            ),
            message(2, User, vec![result_for("b", "ok", source(User))]),
            text_message(3, Assistant, "The tests pass."),
        ])
    }

    #[test]
    fn call_number_counts_calls_read_hides_and_result_names_its_tool() {
        let transcript = a_result_of_a_second_call();

        let output = read(
            &transcript,
            None,
            ProtocolOptions {
                tool_results: true,
                ..options()
            },
        );

        assert!(output.contains("\nm2 call=m1.2 tool=Bash\n"), "{output}");
    }

    #[test]
    fn shown_call_doesnt_add_tool_to_its_result() {
        let transcript = a_result_of_a_second_call();

        let output = read(&transcript, None, every_flag());

        assert!(output.contains("\nm2 call=m1.2\n"), "{output}");
    }

    #[test]
    fn result_whose_call_is_outside_range_names_its_tool() {
        let transcript = a_result_of_a_second_call();

        let output = read(
            &transcript,
            Some(MessageRange { start: 2, end: 3 }),
            every_flag(),
        );

        assert!(output.contains("\nm2 call=m1.2 tool=Bash\n"), "{output}");
    }

    /// m1 is too long for the budget to keep beside m2, the last message.
    #[test]
    fn result_names_tool_of_call_budget_omits() {
        use AgentMessageRole::{Assistant, User};
        let mut announcing = text_message(1, Assistant, &"I'll run the tests. ".repeat(150));
        announcing
            .parts
            .push(call_with_id("b", "Bash", "cargo test", source(Assistant)));
        let transcript = transcript(vec![
            announcing,
            message(2, User, vec![result_for("b", "ok", source(User))]),
        ]);

        let output = read_tail(
            &transcript,
            None,
            2,
            ProtocolOptions {
                budget: Some(400),
                ..every_flag()
            },
        );

        assert_eq!(addresses(&output), ["m2"], "{output}");
        assert!(output.contains("\nm2 call=m1.1 tool=Bash\n"), "{output}");
    }

    /// m1's first call is too long for the budget to keep m1 whole, and its
    /// truncation drops m1.2's record: m2 names the tool of each call it
    /// answers, m1.1's too.
    #[test]
    fn result_names_every_tool_when_truncation_drops_one_of_its_calls() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![
                    call_with_id("e", "Edit", &"x".repeat(1_000), source(Assistant)),
                    call_with_id("b", "Bash", "cargo test", source(Assistant)),
                ],
            ),
            message(
                2,
                User,
                vec![
                    result_for("e", "edited", source(User)),
                    result_for("b", "ok", source(User)),
                ],
            ),
        ]);

        let output = read(
            &transcript,
            None,
            ProtocolOptions {
                budget: Some(600),
                ..every_flag()
            },
        );

        assert_eq!(addresses(&output), ["m1.1", "m2"], "{output}");
        assert!(
            output.contains("\nm2 call=m1.1,m1.2 tool=Edit,Bash\n"),
            "{output}"
        );
    }

    #[test]
    fn result_of_several_calls_names_their_tools_only_when_read_hides_them() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![
                    call_with_id("e", "Edit", "edit notes.md", source(Assistant)),
                    call_with_id("b", "Bash", "cargo test", source(Assistant)),
                ],
            ),
            message(
                2,
                User,
                vec![
                    result_for("e", "edited", source(User)),
                    result_for("b", "ok", source(User)),
                ],
            ),
        ]);
        let tool_results = ProtocolOptions {
            tool_results: true,
            ..options()
        };

        let hiding_calls = read(&transcript, None, tool_results);
        let showing_calls = read(&transcript, None, every_flag());

        assert!(
            hiding_calls.contains("\nm2 call=m1.1,m1.2 tool=Edit,Bash\n"),
            "{hiding_calls}"
        );
        assert!(
            showing_calls.contains("\nm2 call=m1.1,m1.2\n"),
            "{showing_calls}"
        );
    }

    /// m1's `exec` call is split in two parts, and m2 answers both.
    #[test]
    fn result_of_split_call_names_its_parts_as_one_range() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![
                    call_with_id("x", "exec", "git status", source(Assistant)),
                    call_with_id("x#2", "exec", "git diff", source(Assistant)),
                ],
            ),
            message(2, User, vec![result_for("x", "clean", source(User))]),
        ]);
        let tool_results = ProtocolOptions {
            tool_results: true,
            ..options()
        };

        let showing_calls = read(&transcript, None, every_flag());
        let hiding_calls = read(&transcript, None, tool_results);

        assert_eq!(
            records_after_conversation(&showing_calls),
            ["m1.1 result=m2", "m1.2 result=m2", "m2 call=m1.1..2"],
            "{showing_calls}"
        );
        assert!(
            hiding_calls.contains("\nm2 call=m1.1..2 tool=exec\n"),
            "{hiding_calls}"
        );
    }

    #[test]
    fn outline_with_tool_results_names_tool_of_each_call() {
        let transcript = a_result_of_a_second_call();

        let output = format_outline(
            &resolved("session.jsonl"),
            &transcript,
            ProtocolOptions {
                tool_results: true,
                ..options()
            },
        );

        assert!(
            output.contains("\nm2 call=m1.2 tool=Bash chars=2 | ok\n"),
            "{output}"
        );
    }

    #[test]
    fn call_with_hook_result_names_both_result_messages() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![call_with_id("a", "Bash", "cargo fmt", source(Assistant))],
            ),
            message(2, User, vec![result_for("a", "ok", source(User))]),
            message(
                3,
                User,
                vec![result_for("a", "PostToolUse hook: formatted", source(User))],
            ),
        ]);

        let output = read(&transcript, None, every_flag());

        assert!(output.contains("\nm1.1 result=m2,m3\n"), "{output}");
        assert!(output.contains("\nm3 call=m1.1\n"), "{output}");
    }

    #[test]
    fn unknown_call_id_doesnt_link_call_to_result() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![call_with_id("unknown", "exec", "ls", source(Assistant))],
            ),
            message(2, User, vec![result_for("unknown", "a.txt", source(User))]),
        ]);

        let output = read(&transcript, None, every_flag());

        assert_eq!(
            records_after_conversation(&output),
            ["m1.1", "m2 result"],
            "{output}"
        );
    }

    /// m2 shows its text and hides its calls; m3 and m4 answer them. m6's call
    /// and its result, m7, are hidden together.
    #[test]
    fn run_of_hidden_results_names_calls_they_answer_outside_run() {
        use AgentMessageRole::{Assistant, User};
        let mut announcing = text_message(2, Assistant, "I'll read the notes and run the tests.");
        announcing.parts.extend([
            call_with_id("r", "Read", "cat notes.md", source(Assistant)),
            call_with_id("b", "Bash", "cargo test", source(Assistant)),
        ]);
        let transcript = transcript(vec![
            text_message(1, User, "Check the notes"),
            announcing,
            message(3, User, vec![result_for("r", "notes", source(User))]),
            message(4, User, vec![result_for("b", "ok", source(User))]),
            text_message(5, Assistant, "Both done."),
            message(
                6,
                Assistant,
                vec![call_with_id("g", "Bash", "git status", source(Assistant))],
            ),
            message(7, User, vec![result_for("g", "clean", source(User))]),
        ]);

        let output = read(&transcript, None, options());

        assert!(
            output.contains("\nm3..m4 hidden tool-results=2 calls=m2.1..2\n"),
            "{output}"
        );
        assert!(
            output.ends_with("\nm6..m7 hidden tools=1 tool-results=1\n"),
            "{output}"
        );
    }

    #[test]
    fn hidden_result_below_its_printed_call_doesnt_name_call() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![call_with_id("b", "Bash", "cargo test", source(Assistant))],
            ),
            message(2, User, vec![result_for("b", "ok", source(User))]),
        ]);

        let output = read(
            &transcript,
            None,
            ProtocolOptions {
                tools: true,
                ..options()
            },
        );

        assert_eq!(
            records_after_conversation(&output),
            ["m1.1 result=m2", "m2 hidden tool-results=1"],
            "{output}"
        );
    }

    /// Three runs of `cargo test`, each a call and the result it printed.
    fn three_test_runs(result: &str) -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(
            ["a", "b", "c"]
                .iter()
                .enumerate()
                .flat_map(|(index, id)| {
                    let call = 2 * index + 1;
                    [
                        message(
                            call,
                            Assistant,
                            vec![call_with_id(id, "Bash", "cargo test", source(Assistant))],
                        ),
                        message(call + 1, User, vec![result_for(id, result, source(User))]),
                    ]
                })
                .collect(),
        )
    }

    #[test]
    fn repeated_body_and_repeated_call_name_their_first_copy() {
        let output = read(&three_test_runs("12 passed"), None, every_flag());

        assert!(
            output.ends_with(concat!(
                "\nm1.1 result=m2\n",
                "| Bash: cargo test\n",
                "m2 call=m1.1\n",
                "| 12 passed\n",
                "m3.1 result=m4 same=m1.1\n",
                "m4 call=m3.1 same=m2\n",
                "m5.1 result=m6 same=m1.1\n",
                "m6 call=m5.1 same=m2\n"
            )),
            "{output}"
        );
    }

    /// m2 launches `alpha` and `beta`; each hands back the same final
    /// answer in its first message.
    #[test]
    fn sub_agents_body_doesnt_repeat_another_sub_agents_copy() {
        use AgentMessageRole::{Assistant, User};
        let answer = |ordinal, label: &str, launch: &str| {
            subagent_message(
                ordinal,
                Assistant,
                vec![AgentMessagePart::Text {
                    text: "The notes list the release steps.".to_owned(),
                    source: source(Assistant),
                }],
                label,
                launch,
            )
        };
        let transcript = transcript(vec![
            text_message(1, User, "Survey the repo"),
            message(
                2,
                Assistant,
                vec![
                    agent_call("toolu_alpha", "alpha", "Explore"),
                    agent_call("toolu_beta", "beta", "Explore"),
                ],
            ),
            answer(3, "alpha", "toolu_alpha"),
            answer(4, "beta", "toolu_beta"),
        ]);

        let output = read(&transcript, None, every_flag());

        assert!(
            output.ends_with("\ns2:m1\n| The notes list the release steps.\n"),
            "{output}"
        );
    }

    #[test]
    fn repeat_shorter_than_its_same_atom_prints_its_lines() {
        let output = read(&three_test_runs("ok"), None, every_flag());

        assert!(
            output.ends_with(concat!(
                "\nm5.1 result=m6 same=m1.1\n",
                "m6 call=m5.1\n",
                "| ok\n"
            )),
            "{output}"
        );
        assert!(!output.contains(" same=m2"), "{output}");
    }

    /// 30 replies of `ok` are as long as 30 distinct two-character replies:
    /// that read's length is their full size.
    #[test]
    fn budget_of_their_full_size_doesnt_omit_any_of_thirty_replies_of_ok() {
        let replies = |text: &dyn Fn(usize) -> String| {
            transcript(
                (1..=30)
                    .map(|ordinal| {
                        text_message(ordinal, AgentMessageRole::Assistant, &text(ordinal))
                    })
                    .collect(),
            )
        };
        let full_size = read(
            &replies(&|ordinal| format!("{ordinal:02}")),
            None,
            options(),
        )
        .chars()
        .count();

        let output = read(&replies(&|_| "ok".to_owned()), None, with_budget(full_size));

        assert!(output.contains(" over-budget=none"), "{output}");
        assert_eq!(output.matches("\n| ok\n").count(), 30, "{output}");
    }

    /// A tail read keeps m3 whole first, then m1 truncated: m1's copy of the
    /// body is printed first but not whole.
    #[test]
    fn truncated_copy_doesnt_become_target_of_repeat() {
        use AgentMessageRole::{Assistant, User};
        let body = "x".repeat(3_000);
        let transcript = transcript(vec![
            text_message(1, Assistant, &body),
            text_message(2, User, "a short question"),
            text_message(3, Assistant, &body),
        ]);

        let whole = read(&transcript, None, with_budget(10_000));
        let truncated = read_tail(&transcript, None, 3, with_budget(3_600));

        assert!(whole.contains("\nm3 same=m1\n"), "{whole}");
        assert_eq!(addresses(&truncated), ["m1", "m2", "m3"], "{truncated}");
        assert!(truncated.contains(OVER_BUDGET_MARKER), "{truncated}");
        assert!(
            truncated.ends_with(&format!("\nm3\n| {body}\n")),
            "{truncated}"
        );
    }

    /// The identical replies count toward the budget as the distinct ones of
    /// the same length do, though they print `same=`.
    #[test]
    fn budget_counts_repeated_body_at_full_size() {
        let replies = |text: &dyn Fn(usize) -> String| {
            transcript(
                (1..=30)
                    .map(|ordinal| {
                        text_message(ordinal, AgentMessageRole::Assistant, &text(ordinal))
                    })
                    .collect(),
            )
        };
        let identical = replies(&|_| "reply 00 with padding".to_owned());
        let distinct = replies(&|ordinal| format!("reply {ordinal:02} with padding"));
        let header_atom = |output: &str, name: &str| {
            crate::agent::test_support::atom(output.lines().next().unwrap(), name)
                .map(str::to_owned)
        };

        let identical_read = read(&identical, None, with_budget(600));
        let distinct_read = read(&distinct, None, with_budget(600));

        assert!(identical_read.contains(" same=m1\n"), "{identical_read}");
        assert_eq!(
            header_atom(&identical_read, "over-budget"),
            header_atom(&distinct_read, "over-budget")
        );
        assert!(identical_read.chars().count() < distinct_read.chars().count());
    }

    #[test]
    fn only_single_message_read_shows_anchor() {
        let transcript = timed_replies(3, 10);

        let one = read(&transcript, Some(MessageRange::single(2)), options());
        let several = read(
            &transcript,
            Some(MessageRange { start: 1, end: 2 }),
            options(),
        );

        assert!(
            records(&one)
                .iter()
                .any(|record| record.starts_with("m2 ") && record.contains(" anchor=ma_")),
            "{one}"
        );
        assert!(!several.contains("anchor="), "{several}");
    }

    /// A day apart: their local dates differ in every zone. m2's parts are
    /// written over a day.
    #[test]
    fn read_states_day_before_its_first_record_and_wherever_date_changes() {
        use AgentMessageRole::{Assistant, User};
        let mut overnight = text_message_at(
            2,
            Assistant,
            "I'll keep the job running.",
            "2026-10-15T12:00:00Z",
        );
        overnight
            .parts
            .extend(text_message_at(2, Assistant, "It finished.", "2026-10-16T12:00:05Z").parts);
        let transcript = transcript(vec![
            text_message_at(1, User, "Start the job", "2026-10-14T12:00:00Z"),
            overnight,
            text_message_at(3, User, "Thanks", "2026-10-16T12:00:10Z"),
        ]);

        let output = read(&transcript, None, options());

        assert!(
            output.starts_with(&format!(
                "protocol agent-read cut=none chars=6000 policy=text over-budget=none{}\n",
                tz_at("2026-10-14T12:00:00Z")
            )),
            "{output}"
        );
        assert_eq!(
            records_after_conversation(&output),
            [
                day_record("2026-10-14T12:00:00Z"),
                format!(
                    "m1 user{}",
                    record_time("2026-10-14T12:00:00Z", "2026-10-14T12:00:00Z")
                ),
                day_record("2026-10-15T12:00:00Z"),
                format!(
                    "m2{}",
                    record_time("2026-10-15T12:00:00Z", "2026-10-16T12:00:05Z")
                ),
                day_record("2026-10-16T12:00:10Z"),
                format!(
                    "m3 user{}",
                    record_time("2026-10-16T12:00:10Z", "2026-10-16T12:00:10Z")
                ),
            ],
            "{output}"
        );
    }

    /// The date of the reply after m1 in [`calls_across_midnight`].
    #[derive(Clone, Copy, Debug)]
    enum ReplyDate {
        /// A minute after midnight, the date of m1's last records.
        NextDay,
        /// Five seconds before midnight, the date of m1's first records.
        FirstDay,
    }

    /// The headers of the calls in a budget sweep's fixture.
    #[derive(Clone, Copy, Debug)]
    enum CallHeaders {
        /// `Bash: cargo build --release`, then 118 characters each.
        Varied,
        /// [`LONG_HEADER_CHARS`] characters each.
        Long,
    }

    const LONG_HEADER_CHARS: usize = 200;

    impl CallHeaders {
        /// The shell command of call `index`, from 0.
        fn command(self, index: usize) -> String {
            match (self, index) {
                (Self::Varied, 0) => "cargo build --release".to_string(),
                (Self::Varied, _) => format!("cargo test --test suite_{index} {}", "y".repeat(80)),
                (Self::Long, _) => {
                    let command = format!("cargo test --test suite_{index} ");
                    let padding = LONG_HEADER_CHARS - "Bash: ".len() - command.len();
                    format!("{command}{}", "y".repeat(padding))
                }
            }
        }
    }

    /// m1's body of `body_chars` characters is written a minute before local
    /// midnight. Its `calls` calls follow 20 seconds apart from 20 seconds
    /// before midnight, each with its result in m1 10 seconds later: the
    /// first call and its result before midnight, the others from midnight
    /// on. m2 is a short reply on `reply`'s date.
    fn calls_across_midnight(
        body_chars: usize,
        calls: usize,
        headers: CallHeaders,
        reply: ReplyDate,
    ) -> AgentTranscript {
        use AgentMessageRole::Assistant;
        use chrono::TimeZone;
        let midnight = chrono::Local
            .with_ymd_and_hms(2026, 10, 15, 0, 0, 0)
            .single()
            .unwrap();
        let at = |seconds: i64| {
            (midnight + chrono::Duration::seconds(seconds))
                .with_timezone(&chrono::Utc)
                .to_rfc3339()
        };
        let mut parts = vec![AgentMessagePart::Text {
            text: "x".repeat(body_chars),
            source: source_at(Assistant, &at(-60)),
        }];
        for index in 0..calls {
            let id = format!("t{index}");
            let written = 20 * index as i64 - 20;
            parts.push(call_with_id(
                &id,
                "Bash",
                &headers.command(index),
                source_at(Assistant, &at(written)),
            ));
            parts.push(result_for(
                &id,
                "ok",
                source_at(Assistant, &at(written + 10)),
            ));
        }
        let reply_at = match reply {
            ReplyDate::NextDay => 60,
            ReplyDate::FirstDay => -5,
        };
        transcript(vec![
            message(1, Assistant, parts),
            text_message_at(2, Assistant, "Done.", &at(reply_at)),
        ])
    }

    /// `--tools`, then `--tools --tool-results`.
    fn call_flags() -> [ProtocolOptions; 2] {
        [
            ProtocolOptions {
                tools: true,
                ..options()
            },
            ProtocolOptions {
                tools: true,
                tool_results: true,
                ..options()
            },
        ]
    }

    /// m1 holds a body of `body_chars` characters, then `calls` calls with
    /// long headers, each with its result in m1; m2 is a short reply.
    /// Nothing is timed: a call's record is shorter than its address in
    /// `calls=`.
    fn untimed_calls_after_a_body(body_chars: usize, calls: usize) -> AgentTranscript {
        use AgentMessageRole::Assistant;
        let mut parts = vec![AgentMessagePart::Text {
            text: "x".repeat(body_chars),
            source: source(Assistant),
        }];
        for index in 0..calls {
            let id = format!("t{index}");
            let command = CallHeaders::Long.command(index);
            parts.push(call_with_id(&id, "Bash", &command, source(Assistant)));
            parts.push(result_for(&id, "ok", source(Assistant)));
        }
        transcript(vec![
            message(1, Assistant, parts),
            text_message(2, Assistant, "Done."),
        ])
    }

    /// Expanding m1 past midnight adds a `day` record before m2, back on the
    /// first date.
    fn reply_back_on_the_first_date() -> AgentTranscript {
        calls_across_midnight(180, 2, CallHeaders::Long, ReplyDate::FirstDay)
    }

    /// m1's floor holds records on both sides of midnight.
    fn floor_across_midnight() -> AgentTranscript {
        calls_across_midnight(40, 6, CallHeaders::Varied, ReplyDate::NextDay)
    }

    /// m1's floor ends before midnight, beside m2 on the next day.
    fn floor_before_midnight() -> AgentTranscript {
        calls_across_midnight(180, 2, CallHeaders::Long, ReplyDate::NextDay)
    }

    /// m1 holds a body of 198 characters, then one call: keeping 200
    /// characters, its floor, prints the call header's first character in
    /// place of `calls=m1.1`, two characters fewer than keeping 199.
    fn floor_where_fewer_kept_characters_print_more() -> AgentTranscript {
        untimed_calls_after_a_body(198, 1)
    }

    #[test]
    fn read_fits_each_sampled_budget() {
        let [tools, tools_and_results] = call_flags();
        for (transcript, options) in [
            (reply_back_on_the_first_date(), tools),
            (floor_across_midnight(), tools_and_results),
            (floor_where_fewer_kept_characters_print_more(), tools),
        ] {
            for (budget, output) in stepped_reads(&transcript, options, 37) {
                assert!(
                    output.chars().count() <= budget,
                    "output exceeds budget {budget}: {output}"
                );
            }
        }
    }

    /// The `cut=` of each read `read_at` prints at `samples` budgets at
    /// fixed steps from [`SMALLEST_SWEPT_BUDGET`], each read's `full=`
    /// checked.
    fn cuts_at_sampled_budgets(
        samples: usize,
        read_at: impl Fn(Option<usize>) -> String,
    ) -> BTreeSet<String> {
        let sampled_budgets = |unbudgeted_chars: usize| {
            let step = unbudgeted_chars.saturating_sub(SMALLEST_SWEPT_BUDGET) / samples;
            stepped_budgets(unbudgeted_chars, step.max(1))
        };
        cuts_checking_full(sampled_budgets, read_at)
    }

    /// An output one digit short of the next power of ten needs a budget
    /// with one digit more.
    #[test]
    fn smallest_budget_fitting_counts_digits_of_budget_it_names() {
        let cases = [
            (0, 1),
            (8, 9),
            (9, 11),
            (97, 99),
            (98, 101),
            (99, 102),
            (996, 999),
            (997, 1_001),
            (999, 1_003),
            (9_996, 10_001),
        ];

        for (chars, budget) in cases {
            assert_eq!(
                smallest_budget_fitting(chars),
                budget,
                "{chars} characters and the digits of `chars=` fit budget {budget} and no smaller one"
            );
        }
    }

    #[test]
    fn truncated_read_names_budget_printing_every_entry() {
        let [tools, tools_and_results] = call_flags();
        let replies = timed_replies(12, 300);
        let one_reply = timed_replies(1, 100);
        let (session, other_session) = (resolved("session.jsonl"), resolved("other.jsonl"));
        let request = |resolved, transcript, range| ReadRequest {
            resolved,
            transcript,
            range,
            subagent: None,
            call: None,
            shortened_to: None,
            context_around_calls: None,
        };
        let with = |options: ProtocolOptions, budget| ProtocolOptions { budget, ..options };
        let mut cuts = BTreeSet::new();
        for (transcript, options) in [
            (reply_back_on_the_first_date(), tools),
            (floor_across_midnight(), tools_and_results),
            (replies.clone(), options()),
        ] {
            cuts.extend(cuts_at_sampled_budgets(12, |budget| {
                read(&transcript, None, with(options, budget))
            }));
        }
        cuts.extend(cuts_at_sampled_budgets(12, |budget| {
            let hit = ProtocolHit {
                subagent: None,
                conversation_full_ref: None,
                range: MessageRange::single(6),
            };
            let requests = [request(&session, &replies, None)];
            format_read(&requests, Some(hit), None, with(options(), budget)).unwrap()
        }));
        cuts.extend(cuts_at_sampled_budgets(12, |budget| {
            read_tail(&replies, None, 8, with(options(), budget))
        }));
        // A tail read keeps each request's end first; omitting the start of
        // a later request leaves a gap after an earlier one.
        let long_replies = timed_replies(3, 2_000);
        for (earlier, later) in [
            (&one_reply, &replies),
            (&one_reply, &long_replies),
            (&long_replies, &replies),
        ] {
            cuts.extend(cuts_at_sampled_budgets(24, |budget| {
                let requests = [
                    request(&other_session, earlier, None),
                    request(&session, later, None),
                ];
                read_tails(&requests, 2, with(options(), budget))
            }));
        }
        let long_reply = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            &"a line of test output\n".repeat(60),
        )]);
        cuts.extend(cuts_at_sampled_budgets(12, |budget| {
            let slice = ReadSlice::Lines("1..40".parse().unwrap());
            let requests = [request(
                &session,
                &long_reply,
                Some(MessageRange::single(1)),
            )];
            format_read(&requests, None, Some(&slice), with(options(), budget)).unwrap()
        }));

        let every_cut = [
            "none",
            "tail",
            "head",
            "hit",
            "head+hit",
            "head+hit+tail",
            "body",
            "body+tail",
            "body+head",
            "body+hit",
            "body+head+hit",
            "body+head+hit+tail",
        ];
        assert_eq!(
            cuts,
            every_cut.map(str::to_owned).into(),
            "each cut= a read prints"
        );
    }

    /// Checked where a truncation keeps more than its floor: shrinking it to
    /// its floor makes room for the message.
    #[test]
    fn larger_budget_doesnt_omit_message_smaller_one_showed() {
        let [tools, tools_and_results] = call_flags();
        for (transcript, options) in [
            (reply_back_on_the_first_date(), tools),
            (
                calls_across_midnight(180, 2, CallHeaders::Varied, ReplyDate::FirstDay),
                tools,
            ),
            // m1's floor ends on its first call header's first character.
            (
                calls_across_midnight(198, 2, CallHeaders::Long, ReplyDate::NextDay),
                tools_and_results,
            ),
        ] {
            let mut shown_by_a_smaller_budget = BTreeSet::new();
            for (budget, output) in stepped_reads(&transcript, options, 31) {
                let Some(shown) = shown_messages(&output) else {
                    continue;
                };
                if any_truncation_keeps_more_than_its_floor(&output) {
                    assert!(
                        shown.is_superset(&shown_by_a_smaller_budget),
                        "budget {budget} omits a message a smaller budget showed: {output}"
                    );
                }
                shown_by_a_smaller_budget.extend(shown);
            }
        }
    }

    #[test]
    fn read_keeps_every_floor_beside_another_message_or_once_smaller_budget_did() {
        let [tools, _] = call_flags();
        for (transcript, options) in [
            (floor_across_midnight(), tools),
            (floor_before_midnight(), tools),
            (floor_where_fewer_kept_characters_print_more(), tools),
        ] {
            let mut shown_with_every_floor = HashSet::new();
            for (budget, output) in stepped_reads(&transcript, options, 29) {
                let Some(shown) = shown_messages(&output) else {
                    continue;
                };
                let keeps_every_floor = every_truncation_keeps_its_floor(&output);
                if shown.len() > 1 {
                    assert!(
                        keeps_every_floor,
                        "budget {budget} truncates below a floor beside another message: {output}"
                    );
                }
                if shown_with_every_floor.contains(&shown) {
                    assert!(
                        keeps_every_floor,
                        "budget {budget} truncates below a floor though a smaller budget showed the same messages with every floor: {output}"
                    );
                }
                if keeps_every_floor {
                    shown_with_every_floor.insert(shown);
                }
            }
        }
    }

    /// Each budget with its read of `transcript` with `options`: every
    /// `step`th budget from [`SMALLEST_SWEPT_BUDGET`], then the unbudgeted
    /// read's length.
    fn stepped_reads(
        transcript: &AgentTranscript,
        options: ProtocolOptions,
        step: usize,
    ) -> impl Iterator<Item = (usize, String)> + '_ {
        let unbudgeted = read(
            transcript,
            None,
            ProtocolOptions {
                budget: None,
                ..options
            },
        );
        stepped_budgets(unbudgeted.chars().count(), step).map(move |budget| {
            let output = read(
                transcript,
                None,
                ProtocolOptions {
                    budget: Some(budget),
                    ..options
                },
            );
            (budget, output)
        })
    }

    const SMALLEST_SWEPT_BUDGET: usize = 300;

    fn stepped_budgets(unbudgeted_chars: usize, step: usize) -> impl Iterator<Item = usize> {
        (SMALLEST_SWEPT_BUDGET..unbudgeted_chars)
            .step_by(step)
            .chain([unbudgeted_chars])
    }

    /// The messages `output` shows records of; `None` when the read is cut
    /// short: not even the first message's records fit.
    fn shown_messages(output: &str) -> Option<BTreeSet<String>> {
        output.ends_with('\n').then(|| {
            addresses(output)
                .into_iter()
                .filter_map(|address| address.split('.').next())
                .map(str::to_owned)
                .collect()
        })
    }

    /// A truncation ending on a line break shows one character fewer.
    fn every_truncation_keeps_its_floor(output: &str) -> bool {
        kept_chars_of_truncations(output)
            .iter()
            .all(|&chars| chars + 1 >= TRUNCATION_FLOOR_CHARS)
    }

    fn any_truncation_keeps_more_than_its_floor(output: &str) -> bool {
        kept_chars_of_truncations(output)
            .iter()
            .any(|&chars| chars > TRUNCATION_FLOOR_CHARS)
    }

    /// m1's floor ends next to the start of its first call header after a
    /// body of 198 to 201 characters.
    #[test]
    fn truncation_keeps_most_characters_that_fit_each_sampled_room() {
        let resolved = resolved("session.jsonl");
        let hidden = HiddenParts::default();
        for body_chars in 198..=201 {
            for calls in [1, 2] {
                for options in call_flags() {
                    let transcript = untimed_calls_after_a_body(body_chars, calls);
                    let index = TranscriptIndex::of(&transcript);
                    let rendered = shown_message(
                        &resolved,
                        &transcript.messages[0],
                        &index,
                        options,
                        CallLines::Collapsed,
                        Zone::System,
                    )
                    .unwrap();
                    let chars = |truncation: Option<&Truncation>| {
                        rendered.measured_chars(&hidden, truncation)
                    };
                    let chars_keeping = (0..rendered.content.text.chars().count())
                        .map(|keep| chars(Some(&rendered.truncation_keeping(keep))))
                        .collect::<Vec<_>>();
                    let rooms = sampled_rooms(&chars_keeping, chars(None));

                    for room in rooms {
                        let most = (0..chars_keeping.len())
                            .filter(|&keep| chars_keeping[keep] <= room)
                            .max();
                        let fitted = rendered.truncated_to_fit(room, chars);

                        assert_eq!(
                            fitted.map(|truncation| truncation.kept_chars),
                            most,
                            "body {body_chars}, {calls} calls, tool results {}: room {room} doesn't keep the most characters that fit",
                            options.tool_results
                        );
                    }
                }
            }
        }
    }

    /// Dropping a call header's first character from a truncation can print
    /// two characters more: the call's address in `calls=` prints in its
    /// place.
    const SAMPLED_ROOMS_EITHER_SIDE: usize = 2;

    /// The room holding no content, the room one character short of the
    /// whole, and the rooms within [`SAMPLED_ROOMS_EITHER_SIDE`] of
    /// `chars_keeping` at the floor and on both sides of each place where
    /// keeping one more character doesn't print exactly one more, such as
    /// where a call header or tool result starts to print.
    fn sampled_rooms(chars_keeping: &[usize], whole_chars: usize) -> BTreeSet<usize> {
        let empty = chars_keeping[0];
        let rooms_near_keeping = |keep: usize| {
            let room = chars_keeping[keep];
            room - SAMPLED_ROOMS_EITHER_SIDE..=room + SAMPLED_ROOMS_EITHER_SIDE
        };
        let keeps_beside_uneven_steps = (1..chars_keeping.len())
            .filter(|&keep| chars_keeping[keep] != chars_keeping[keep - 1] + 1)
            .flat_map(|keep| [keep - 1, keep]);
        std::iter::once(TRUNCATION_FLOOR_CHARS)
            .chain(keeps_beside_uneven_steps)
            .flat_map(rooms_near_keeping)
            .chain([empty, whole_chars - 1])
            .filter(|room| (empty..whole_chars).contains(room))
            .collect()
    }

    #[test]
    fn truncation_keeps_its_floor_when_keeping_fewer_characters_prints_more() {
        let transcript = floor_where_fewer_kept_characters_print_more();
        let resolved = resolved("session.jsonl");
        let index = TranscriptIndex::of(&transcript);
        let rendered = shown_message(
            &resolved,
            &transcript.messages[0],
            &index,
            call_flags()[0],
            CallLines::Collapsed,
            Zone::System,
        )
        .unwrap();
        let hidden = HiddenParts::default();
        let chars_keeping =
            |keep| rendered.measured_chars(&hidden, Some(&rendered.truncation_keeping(keep)));
        let room = chars_keeping(TRUNCATION_FLOOR_CHARS);

        let fitted = rendered.truncated_to_fit(room, |truncation| {
            rendered.measured_chars(&hidden, truncation)
        });

        assert!(chars_keeping(TRUNCATION_FLOOR_CHARS - 1) > room);
        assert_eq!(
            fitted.map(|truncation| truncation.kept_chars),
            Some(TRUNCATION_FLOOR_CHARS)
        );
    }

    #[test]
    fn message_expanded_past_midnight_keeps_reply_back_on_its_first_date() {
        let output = read(
            &reply_back_on_the_first_date(),
            None,
            ProtocolOptions {
                budget: Some(850),
                tools: true,
                ..options()
            },
        );

        assert!(output.chars().count() <= 850, "{output}");
        assert!(
            output.contains(OVER_BUDGET_MARKER),
            "m1 is truncated: {output}"
        );
        assert!(
            output.contains("\nday 2026-10-15"),
            "m1 is expanded past midnight: {output}"
        );
        assert!(output.contains("| Done.\n"), "{output}");
    }

    #[test]
    fn floor_holding_records_on_both_sides_of_midnight_is_kept_beside_next_days_reply() {
        assert_m1_keeps_its_floor_beside_m2(&floor_across_midnight(), 683);
    }

    #[test]
    fn floor_ending_before_midnight_is_kept_beside_next_days_reply() {
        assert_m1_keeps_its_floor_beside_m2(&floor_before_midnight(), 647);
    }

    /// Asserts that `budget` is the smallest budget showing m2 in the read of
    /// `transcript` with `--tools`, and that this read fits it and shows m1
    /// truncated to its floor. A `day` record charged twice or missed
    /// truncates m1 below its floor or omits m2.
    fn assert_m1_keeps_its_floor_beside_m2(transcript: &AgentTranscript, budget: usize) {
        let read_with_budget = |budget| {
            read(
                transcript,
                None,
                ProtocolOptions {
                    budget: Some(budget),
                    tools: true,
                    ..options()
                },
            )
        };
        let output_one_below = read_with_budget(budget - 1);
        let output = read_with_budget(budget);

        assert!(
            !output_one_below.contains("| Done.\n"),
            "budget {budget} isn't the smallest showing m2; budget {} shows it: {output_one_below}",
            budget - 1
        );
        assert!(
            output.chars().count() <= budget,
            "output exceeds budget {budget}: {output}"
        );
        assert!(output.contains("| Done.\n"), "m2 is omitted: {output}");
        assert_eq!(
            kept_chars_of_truncations(&output),
            [TRUNCATION_FLOOR_CHARS],
            "m1 isn't truncated to its floor: {output}"
        );
    }

    /// January and July: in a zone with daylight saving time, one of them is
    /// in it.
    const WINTER: &str = "2026-01-14T15:00:00Z";
    const SUMMER: &str = "2026-07-14T15:00:00Z";

    /// The `day` record of the UTC time `utc` below records in the offset of
    /// the UTC time `before`.
    fn day_record_after(utc: &str, before: &str) -> String {
        let tz = tz_at(utc);
        if tz == tz_at(before) {
            day_record(utc)
        } else {
            format!("{}{tz}", day_record(utc))
        }
    }

    #[test]
    fn header_names_offset_of_first_day_record_and_later_one_its_own() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message_at(1, User, "Start the job", WINTER),
            text_message_at(2, Assistant, "It finished.", SUMMER),
        ]);

        let output = read(&transcript, None, options());

        assert!(
            output.starts_with(&format!(
                "protocol agent-read cut=none chars=6000 policy=text over-budget=none{}\n",
                tz_at(WINTER)
            )),
            "{output}"
        );
        assert_eq!(
            records_after_conversation(&output),
            [
                day_record(WINTER),
                format!("m1 user{}", record_time(WINTER, WINTER)),
                day_record_after(SUMMER, WINTER),
                format!("m2{}", record_time(SUMMER, SUMMER)),
            ],
            "{output}"
        );
    }

    #[test]
    fn read_of_two_sessions_names_first_sessions_offset_in_its_header() {
        let winter = transcript(vec![text_message_at(
            1,
            AgentMessageRole::User,
            "Start the job",
            WINTER,
        )]);
        let summer = transcript(vec![text_message_at(
            1,
            AgentMessageRole::User,
            "Check the job",
            SUMMER,
        )]);
        let (winter_ref, summer_ref) = (resolved("winter.jsonl"), resolved("summer.jsonl"));

        let output = format_read(
            &[
                whole_session_request(&winter_ref, &winter),
                whole_session_request(&summer_ref, &summer),
            ],
            None,
            None,
            options(),
        )
        .unwrap();

        let records = records(&output);
        assert!(
            records[0].ends_with(&format!(" over-budget=none{}", tz_at(WINTER))),
            "{output}"
        );
        assert_eq!(records[2], day_record(WINTER), "{output}");
        assert!(records[4].starts_with("conversation "), "{output}");
        assert_eq!(records[5], day_record_after(SUMMER, WINTER), "{output}");
    }

    #[test]
    fn outline_of_summer_messages_names_their_offset_in_its_header() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message_at(1, User, "Start the job", WINTER),
            text_message_at(2, User, "Check the job", SUMMER),
            text_message_at(3, Assistant, "It runs.", SUMMER),
        ]);
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            range: Some(MessageRange { start: 2, end: 3 }),
            ..whole_session_request(&resolved, &transcript)
        };

        let output =
            format_outline_with_warnings(&request, None, options(), &[], written_at()).unwrap();

        let lines = output.lines().collect::<Vec<_>>();
        let tz = lines[0]
            .split_whitespace()
            .find(|field| field.starts_with("tz="));
        assert_eq!(tz, Some(tz_at(SUMMER).trim()), "{output}");
        assert_eq!(lines[2], day_record(SUMMER), "{output}");
    }

    #[test]
    fn short_outline_shows_each_message_in_read_shape_with_its_excerpt() {
        use AgentMessageRole::{Assistant, User};
        let at = |second: u32| format!("2026-10-14T15:41:{second:02}Z");
        let transcript = transcript(vec![
            text_message_at(1, User, "Run the tests", &at(20)),
            message(
                2,
                Assistant,
                vec![call_with_id(
                    "a",
                    "Bash",
                    "cargo test",
                    source_at(Assistant, &at(25)),
                )],
            ),
            message(
                3,
                User,
                vec![result_for("a", "ok", source_at(User, &at(31)))],
            ),
        ]);

        let output = format_outline(&resolved("session.jsonl"), &transcript, every_flag());

        let once = |second| record_time(&at(second), &at(second));
        assert_eq!(
            output.lines().skip(2).collect::<Vec<_>>(),
            [
                day_record(&at(20)),
                format!("m1 user{} chars=13 | Run the tests", once(20)),
                format!("m2{} chars=16 | Bash: cargo test", once(25)),
                format!("m3{} call=m2.1 tool=Bash chars=2 | ok", once(31)),
            ],
            "{output}"
        );
    }

    #[test]
    fn outline_names_each_subagent_in_legend_and_in_its_records_addresses() {
        let output = format_outline(
            &resolved("session.jsonl"),
            &session_with_a_scout(),
            every_flag(),
        );

        let records = records(&output);
        assert!(records[1].starts_with("conversation "), "{output}");
        assert_eq!(records[2], SCOUT_LEGEND, "{output}");
        assert!(
            records.contains(&"s1:m1 chars=17 | Reading the tree."),
            "{output}"
        );
        assert!(
            records
                .iter()
                .any(|record| record.starts_with("m4 report from=s1 chars=")),
            "{output}"
        );
        assert!(
            records.iter().any(|record| record.starts_with("m1 user ")),
            "{output}"
        );
    }

    /// m2 launches `alpha` and `beta`. The ten messages after it alternate
    /// between alpha's and beta's; the session's m3 to m20 follow.
    #[test]
    fn outline_segment_names_sub_agents_whose_messages_it_covers() {
        use AgentMessageRole::{Assistant, User};
        let mut messages = vec![
            text_message(1, User, "Survey the repo"),
            message(
                2,
                Assistant,
                vec![
                    agent_call("toolu_alpha", "alpha", "Explore"),
                    agent_call("toolu_beta", "beta", "Explore"),
                ],
            ),
        ];
        messages.extend((3..=12).map(|ordinal| {
            let (label, launch) = if ordinal % 2 == 1 {
                ("alpha", "toolu_alpha")
            } else {
                ("beta", "toolu_beta")
            };
            subagent_message(
                ordinal,
                Assistant,
                vec![AgentMessagePart::Text {
                    text: format!("{label} reads part {ordinal}"),
                    source: source(Assistant),
                }],
                label,
                launch,
            )
        }));
        messages.extend((13..=30).map(|ordinal| text_message(ordinal, Assistant, "noted")));

        let output = format_outline(
            &resolved("session.jsonl"),
            &transcript(messages),
            every_flag(),
        );

        let records = records(&output);
        assert!(
            records[2].starts_with("subagent s1 type=Explore launch=m2 span=s1:m1..m5 "),
            "{output}"
        );
        assert!(
            records[3].starts_with("subagent s2 type=Explore launch=m2 span=s2:m1..m5 "),
            "{output}"
        );
        assert!(
            records
                .iter()
                .any(|record| record.starts_with("seg m2 s1,s2 chars=")),
            "m2's group of 11 messages is a segment of its own: {output}"
        );
        assert!(
            records
                .iter()
                .any(|record| record.starts_with("seg m13..m20 chars=")),
            "{output}"
        );
    }

    fn outline_addresses(output: &str) -> Vec<&str> {
        output
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|first| {
                crate::agent::test_support::split_handle(first)
                    .1
                    .strip_prefix('m')
                    .is_some_and(|number| number.starts_with(|digit: char| digit.is_ascii_digit()))
            })
            .collect()
    }

    #[test]
    fn outline_of_range_holds_messages_of_range() {
        let transcript = session_with_a_scout();
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            range: Some(MessageRange { start: 4, end: 7 }),
            ..whole_session_request(&resolved, &transcript)
        };

        let output =
            format_outline_with_warnings(&request, None, every_flag(), &[], written_at()).unwrap();

        assert_eq!(
            outline_addresses(&output),
            ["s1:m2", "s1:m3", "m3", "m4"],
            "{output}"
        );
    }

    #[test]
    fn outline_of_sub_agent_holds_its_launch_messages_and_report() {
        let transcript = session_with_a_scout();
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            subagent: Some(1),
            ..whole_session_request(&resolved, &transcript)
        };

        let output =
            format_outline_with_warnings(&request, None, options(), &[], written_at()).unwrap();

        assert!(output.contains(" policy=text+subagents "), "{output}");
        assert!(output.contains(&format!("\n{SCOUT_LEGEND}\n")), "{output}");
        assert_eq!(outline_addresses(&output), ["s1:m1", "m4"], "{output}");
    }

    /// The scout's outline holds its launch m2, its messages and its report
    /// m4; m3 is not the scout's. Longer texts make omitting its m2 to the
    /// report shorter than showing them.
    #[test]
    fn truncated_outline_of_sub_agent_continues_with_its_omitted_messages_alone() {
        let mut transcript = session_with_a_scout();
        for index in [3, 4, 6] {
            match &mut transcript.messages[index].parts[0] {
                AgentMessagePart::ToolUse { input, .. } => {
                    input["command"] = json!("ls ".repeat(30))
                }
                AgentMessagePart::ToolResult { content, .. } => {
                    *content = Some(json!("a.rs ".repeat(30)));
                }
                AgentMessagePart::Text { text, .. } => *text = text.repeat(4),
                AgentMessagePart::Thinking { .. } => {}
            }
        }
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            subagent: Some(1),
            ..whole_session_request(&resolved, &transcript)
        };
        let outline_with_budget = |budget| {
            let options = ProtocolOptions {
                budget: Some(budget),
                ..every_flag()
            };
            format_outline_with_warnings(&request, None, options, &[], written_at()).unwrap()
        };

        let output = (100..2_000)
            .map(outline_with_budget)
            .find(|output| output.contains("\ns1:m1 "))
            .unwrap();

        let reference = resolved.reference.canonical();
        assert!(!output.contains("\ns1:m2 "), "{output}");
        assert!(
            output.ends_with(&format!(
                "\ncontinue read refs={reference}:s1:m2..m3,{reference}:m4 tools=true tool-results=true thinking=true subagents=true\n"
            )),
            "{output}"
        );
    }

    /// m2.1 runs the tests and m3 contains its result; m5.1 checks the tree
    /// and m6 contains its result; m4 and m7 are long texts.
    fn call_then_four_messages() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(vec![
            text_message(1, User, "Run the tests"),
            message(
                2,
                Assistant,
                vec![call_with_id("t", "Bash", "cargo test", source(Assistant))],
            ),
            message(3, User, vec![result_for("t", "passed", source(User))]),
            text_message(4, Assistant, &"Checking the tree next. ".repeat(8)),
            message(
                5,
                Assistant,
                vec![call_with_id("u", "Bash", "git status", source(Assistant))],
            ),
            message(6, User, vec![result_for("u", "clean", source(User))]),
            text_message(
                7,
                Assistant,
                &"The tests pass and the tree is clean. ".repeat(8),
            ),
        ])
    }

    /// The `continue read` record of the outline of m2.1 with `-A 4` and
    /// `flags`, at the largest budget that omits the record starting with
    /// `omitted` and the records after it.
    fn continue_record_of_call_outline_omitting(omitted: &str, flags: ProtocolOptions) -> String {
        let transcript = call_then_four_messages();
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            range: Some(MessageRange::single(2)),
            call: Some(CallRange::one(1)),
            context_around_calls: Some(HitContext {
                before: 0,
                after: 4,
            }),
            ..whole_session_request(&resolved, &transcript)
        };
        let outline = |budget| {
            let options = ProtocolOptions { budget, ..flags };
            format_outline_with_warnings(&request, None, options, &[], written_at())
                .expect("outline of m2.1 with -A 4")
        };
        let omitted_record = format!("\n{omitted} ");
        let unbudgeted = outline(None);
        assert!(unbudgeted.contains(&omitted_record), "{unbudgeted}");
        let output = (100..unbudgeted.chars().count())
            .rev()
            .map(|budget| outline(Some(budget)))
            .find(|output| output.ends_with('\n') && !output.contains(&omitted_record))
            .unwrap_or_else(|| panic!("no budget omits {omitted}:\n{unbudgeted}"));
        output
            .lines()
            .find(|line| line.starts_with("continue read "))
            .unwrap_or_else(|| panic!("no continue read record:\n{output}"))
            .to_owned()
    }

    /// The outline of m2.1 with `-A 4` prints a record for the call and one
    /// for its result, and m4 to m7 by its flags: m5.1 and its result in m6
    /// are hidden without `--tools` and `--tool-results`. The budget omits m4
    /// to m7. An outline with `--tools` keeps `tools=true`.
    #[test]
    fn truncated_outline_continue_read_record_repeats_the_outlines_flags() {
        let reference = resolved("session.jsonl").reference.canonical();

        let without_flags = continue_record_of_call_outline_omitting("m4", options());
        let with_tools = continue_record_of_call_outline_omitting(
            "m4",
            ProtocolOptions {
                tools: true,
                ..options()
            },
        );

        assert_eq!(
            without_flags,
            format!(
                "continue read refs={reference}:m4..m7 tools=false tool-results=false thinking=false subagents=false"
            )
        );
        assert_eq!(
            with_tools,
            format!(
                "continue read refs={reference}:m4..m7 tools=true tool-results=false thinking=false subagents=false"
            )
        );
    }

    /// A budget that omits the call's result m3, or the call's record and
    /// its result, continues with the call's address, which shows the call
    /// and its result, then m4 to m7 by the outline's flags.
    #[test]
    fn truncated_outline_continues_omitted_call_or_result_by_the_calls_address() {
        let reference = resolved("session.jsonl").reference.canonical();
        let expected = format!(
            "continue read refs={reference}:m2.1,{reference}:m4..m7 tools=false tool-results=false thinking=false subagents=false"
        );

        let omitting_result = continue_record_of_call_outline_omitting("m3", options());
        let omitting_call = continue_record_of_call_outline_omitting("m2.1", options());

        assert_eq!(omitting_result, expected, "budget omitting m3");
        assert_eq!(omitting_call, expected, "budget omitting m2.1");
    }

    #[test]
    fn outline_of_unknown_sub_agent_is_not_found() {
        let transcript = session_with_a_scout();
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            subagent: Some(2),
            ..whole_session_request(&resolved, &transcript)
        };

        let error =
            format_outline_with_warnings(&request, None, options(), &[], written_at()).unwrap_err();

        assert!(
            matches!(
                &error,
                crate::error::AppError::Agent(AgentError {
                    kind: AgentErrorKind::NotFound,
                    ..
                })
            ),
            "{error}"
        );
    }

    /// m1 runs a command of two lines, m1.1, and `cargo clippy`, m1.2; m2
    /// and m3 hold their results.
    fn two_calls_and_their_results() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let mut reply = text_message(1, Assistant, "Running the checks.");
        reply.parts.extend([
            call_with_id("a", "Bash", "cd src\ncargo test", source(Assistant)),
            call_with_id("b", "Bash", "cargo clippy", source(Assistant)),
        ]);
        transcript(vec![
            reply,
            message(2, User, vec![result_for("a", "ok", source(User))]),
            message(3, User, vec![result_for("b", "clean", source(User))]),
        ])
    }

    /// `agent read REF:m{ordinal}.{number}` of `transcript`.
    fn read_call(
        transcript: &AgentTranscript,
        ordinal: usize,
        number: usize,
        options: ProtocolOptions,
    ) -> Result<String> {
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            range: Some(MessageRange::single(ordinal)),
            call: Some(CallRange::one(number)),
            shortened_to: None,
            context_around_calls: None,
            ..whole_session_request(&resolved, transcript)
        };
        format_read(&[request], None, None, options)
    }

    #[test]
    fn read_of_one_call_shows_every_line_of_its_header_and_its_result() {
        let output = read_call(&two_calls_and_their_results(), 1, 1, options()).unwrap();

        assert!(
            output.starts_with(
                "protocol agent-read cut=none chars=6000 policy=text+tools+tool-results "
            ),
            "{output}"
        );
        assert!(
            output.ends_with(
                "\nm1.1 result=m2\n| Bash: cd src\n|   cargo test\nm2 call=m1.1\n| ok\n"
            ),
            "{output}"
        );
    }

    /// The read of `part`, after the conversation ref, as `agent read`
    /// resolves it in `transcript`.
    fn read_typed_ref(
        transcript: &AgentTranscript,
        part: &str,
        slice: Option<&ReadSlice>,
        options: ProtocolOptions,
    ) -> String {
        let resolved = resolved("session.jsonl");
        let request = typed_ref_request(&resolved, transcript, part, None);
        format_read(&[request], None, slice, options).unwrap()
    }

    /// The request of `agent read` of `part`, after the conversation ref, in
    /// `transcript`, with `-B` and `-A` set to `context`.
    fn typed_ref_request<'a>(
        resolved: &'a ResolvedConversation,
        transcript: &'a AgentTranscript,
        part: &str,
        context: Option<HitContext>,
    ) -> ReadRequest<'a> {
        let mut read_ref =
            crate::agent::refs::parse_read_ref(&format!("ch_123456789abc:{part}")).unwrap();
        if let Some(context) = context {
            read_ref = read_ref.widened(context);
        }
        let range = read_ref.range.map(|range| {
            MessageAddresses::of_transcript(transcript)
                .resolve(range)
                .unwrap()
        });
        ReadRequest {
            resolved,
            transcript,
            range: range.map(|range| range.range),
            subagent: read_ref.subagent.or(range.and_then(|range| range.subagent)),
            call: read_ref.call,
            shortened_to: range.and_then(|range| range.shortened_to),
            context_around_calls: read_ref.context_around_calls,
        }
    }

    /// The outline of `part`, after the conversation ref, as `agent outline`
    /// resolves it in `transcript`.
    fn outline_typed_ref(
        transcript: &AgentTranscript,
        part: &str,
        options: ProtocolOptions,
    ) -> Result<String> {
        let resolved = resolved("session.jsonl");
        let outline_ref =
            crate::agent::refs::parse_outline_ref(&format!("ch_123456789abc:{part}")).unwrap();
        let range = outline_ref.range.map(|range| {
            MessageAddresses::of_transcript(transcript)
                .resolve(range)
                .unwrap()
        });
        let request = ReadRequest {
            resolved: &resolved,
            transcript,
            range: range.map(|range| range.range),
            subagent: outline_ref
                .subagent
                .or(range.and_then(|range| range.subagent)),
            call: outline_ref.call,
            shortened_to: range.and_then(|range| range.shortened_to),
            context_around_calls: None,
        };
        format_outline_with_warnings(&request, None, options, &[], written_at())
    }

    /// m1 runs `cargo fmt`; m2 contains its result and m3 a hook's on it. m4
    /// runs `cargo test`, the last message, without a result.
    fn calls_at_first_and_last_message() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(vec![
            message(
                1,
                Assistant,
                vec![call_with_id("a", "Bash", "cargo fmt", source(Assistant))],
            ),
            message(2, User, vec![result_for("a", "ok", source(User))]),
            message(
                3,
                User,
                vec![result_for("a", "PostToolUse hook: formatted", source(User))],
            ),
            message(
                4,
                Assistant,
                vec![call_with_id("b", "Bash", "cargo test", source(Assistant))],
            ),
        ])
    }

    #[test]
    fn outline_of_call_prints_record_of_call_and_of_each_result() {
        let transcript = calls_at_first_and_last_message();

        let first = outline_typed_ref(&transcript, "m1.1", options()).unwrap();
        let last = outline_typed_ref(&transcript, "m4.1", options()).unwrap();

        assert!(
            first.ends_with(
                "\nm1.1 result=m2,m3 chars=15 | Bash: cargo fmt\n\
                 m2 call=m1.1 tool=Bash chars=2 | ok\n\
                 m3 call=m1.1 tool=Bash chars=27 | PostToolUse hook: formatted\n"
            ),
            "{first}"
        );
        assert!(
            last.ends_with("\nm4.1 chars=16 | Bash: cargo test\n"),
            "{last}"
        );
    }

    #[test]
    fn match_read_of_call_slices_call_and_each_result() {
        let transcript = calls_at_first_and_last_message();
        let slice = ReadSlice::Match {
            texts: vec!["o".to_owned()],
            context: MatchContext {
                before: 0,
                after: 0,
            },
        };

        let output = read_typed_ref(&transcript, "m1.1", Some(&slice), options());

        assert!(
            output.contains(" matched-messages=3 ")
                && output.contains(
                    "\nm1.1 result=m2,m3 slice=match=o context=0 matches=1\n| >1: Bash: cargo fmt\n"
                )
                && output.contains("\nm2 call=m1.1 slice=match=o context=0 matches=1 anchor=ma_")
                && output.contains("\nm3 call=m1.1 slice=match=o context=0 matches=1 anchor=ma_"),
            "{output}"
        );
    }

    /// A read hiding the results of m1's two calls names them `calls=m1.1..2`,
    /// and that address reads both calls with their results, and outlines
    /// them.
    #[test]
    fn printed_range_of_calls_reads_each_call_with_its_result() {
        let transcript = two_calls_and_their_results();
        let hidden = read_typed_ref(&transcript, "m2..m3", None, options());
        let calls = hidden
            .lines()
            .find_map(|line| crate::agent::test_support::atom(line, "calls"))
            .unwrap_or_else(|| panic!("the read names the calls of its hidden results:\n{hidden}"));

        let read = read_typed_ref(&transcript, calls, None, options());
        let outline = outline_typed_ref(&transcript, calls, options()).unwrap();

        assert_eq!(calls, "m1.1..2");
        assert!(
            read.ends_with(
                "\nm1.1 result=m2\n| Bash: cd src\n|   cargo test\n\
                 m1.2 result=m3\n| Bash: cargo clippy\n\
                 m2 call=m1.1\n| ok\nm3 call=m1.2\n| clean\n"
            ),
            "{read}"
        );
        assert!(
            outline.ends_with(
                "\nm1.1 result=m2 chars=25 | Bash: cd src cargo test\n\
                 m1.2 result=m3 chars=18 | Bash: cargo clippy\n\
                 m2 call=m1.1 tool=Bash chars=2 | ok\n\
                 m3 call=m1.2 tool=Bash chars=5 | clean\n"
            ),
            "{outline}"
        );
    }

    /// m1 runs `count` calls, and each later message contains one call's
    /// result, as Claude Code writes them: m2 the result of m1.1.
    fn calls_with_results_in_messages_of_their_own(count: usize) -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let calls = (1..=count)
            .map(|number| {
                call_with_id(
                    &number.to_string(),
                    "Bash",
                    &format!("echo {number}"),
                    source(Assistant),
                )
            })
            .collect();
        let results = (1..=count).map(|number| {
            message(
                number + 1,
                User,
                vec![result_for(&number.to_string(), "ok", source(User))],
            )
        });
        transcript(
            std::iter::once(message(1, Assistant, calls))
                .chain(results)
                .collect(),
        )
    }

    #[test]
    fn outline_of_calls_prints_each_call_and_result_past_short_outline_limit() {
        let count = OUTLINE_SHORT_MESSAGE_LIMIT + 1;
        let transcript = calls_with_results_in_messages_of_their_own(count);

        let outline = outline_typed_ref(&transcript, &format!("m1.1..{count}"), options()).unwrap();

        let expected = (1..=count)
            .map(|number| format!("m1.{number}"))
            .chain((2..=count + 1).map(|number| format!("m{number}")))
            .collect::<Vec<_>>();
        assert_eq!(
            addresses(&outline),
            expected,
            "the outline prints the record of each call and of each result:\n{outline}"
        );
        assert!(
            !outline.lines().any(|line| line.starts_with("seg ")),
            "the outline doesn't print seg records:\n{outline}"
        );
    }

    #[test]
    fn tail_of_call_range_reads_its_last_calls_with_their_results() {
        let transcript = calls_with_results_in_messages_of_their_own(3);
        let resolved = resolved("session.jsonl");
        let read_of = |calls| ReadRequest {
            range: Some(MessageRange::single(1)),
            call: Some(calls),
            shortened_to: None,
            context_around_calls: None,
            ..whole_session_request(&resolved, &transcript)
        };

        let last_two = read_tails(&[read_of(CallRange { first: 1, last: 3 })], 2, options());
        let one_call = read_tails(&[read_of(CallRange::one(2))], 1, options());

        assert_eq!(
            addresses(&last_two),
            ["m1.2", "m1.3", "m3", "m4"],
            "--tail 2 reads the range's last two calls and their results:\n{last_two}"
        );
        assert_eq!(
            addresses(&one_call),
            ["m1.2", "m3"],
            "--tail 1 reads one call and its result:\n{one_call}"
        );
    }

    /// `--tail` on the outline and on `within`'s messages of a range of calls
    /// names the range's last calls.
    #[test]
    fn tail_of_call_range_outlines_and_searches_its_last_calls() {
        let transcript = calls_with_results_in_messages_of_their_own(3);
        let resolved = resolved("session.jsonl");
        let calls = |first, last| ReadRequest {
            range: Some(MessageRange::single(1)),
            call: Some(CallRange { first, last }),
            ..whole_session_request(&resolved, &transcript)
        };
        let two = NonZeroUsize::new(2).unwrap();
        let outline = |request, tail| {
            format_outline_with_warnings(&request, tail, options(), &[], written_at()).unwrap()
        };
        let searched = |request, tail| {
            let (ordinals, called) = requested_ordinals_and_called_parts(&request, tail).unwrap();
            (
                ordinals,
                called.map(|called| (called.ordinal, called.parts)),
            )
        };
        let tail = Tail {
            count: two,
            window: TimeFilter::default(),
            zone: written_at().timezone(),
        };

        assert_eq!(
            outline(calls(1, 3), Some(two)),
            outline(calls(2, 3), None),
            "outline --tail 2 of m1.1..3 outlines m1.2..3 and their results"
        );
        assert_eq!(
            searched(calls(1, 3), Some(tail)),
            searched(calls(2, 3), None),
            "within --tail 2 of m1.1..3 searches m1.2..3 and their results"
        );
    }

    /// The detail of the `--lines` error on `calls` of m1 in `transcript`,
    /// each ref named `REF`.
    fn lines_on_calls_detail(transcript: &AgentTranscript, calls: CallRange) -> String {
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            range: Some(MessageRange::single(1)),
            call: Some(calls),
            ..whole_session_request(&resolved, transcript)
        };
        lines_on_calls_error(&request)
            .unwrap()
            .expect("a read of calls")
            .detail
            .replace(&resolved.reference.canonical(), "REF")
    }

    #[test]
    fn lines_on_call_range_names_calls_message_and_each_message_containing_result() {
        let transcript = calls_with_results_in_messages_of_their_own(3);

        assert_eq!(
            lines_on_calls_detail(&transcript, CallRange { first: 1, last: 3 }),
            "--lines slices one message; use REF:m1 --tools for the calls or \
             REF:m2,REF:m3,REF:m4 --tool-results for their results"
        );
    }

    #[test]
    fn lines_on_call_with_results_in_two_messages_names_both() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![call_with_id("a", "Bash", "cargo test", source(Assistant))],
            ),
            message(2, User, vec![result_for("a", "running", source(User))]),
            message(3, User, vec![result_for("a", "passed", source(User))]),
        ]);

        assert_eq!(
            lines_on_calls_detail(&transcript, CallRange::one(1)),
            "--lines slices one message; use REF:m1 --tools for the call or \
             REF:m2,REF:m3 --tool-results for its results"
        );
    }

    /// m2 runs `cargo test`, m2.1, and `cargo clippy`, m2.2, between two
    /// texts. m3 contains a result of m2.1; m4 its last and m2.2's. m5 runs
    /// `cargo fmt` without a result.
    fn calls_with_results_in_two_messages_between_texts() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(vec![
            text_message(1, User, "Run the checks."),
            message(
                2,
                Assistant,
                vec![
                    call_with_id("t", "Bash", "cargo test", source(Assistant)),
                    call_with_id("c", "Bash", "cargo clippy", source(Assistant)),
                ],
            ),
            message(3, User, vec![result_for("t", "running", source(User))]),
            message(
                4,
                User,
                vec![
                    result_for("t", "passed", source(User)),
                    result_for("c", "clean", source(User)),
                ],
            ),
            message(
                5,
                Assistant,
                vec![call_with_id("f", "Bash", "cargo fmt", source(Assistant))],
            ),
            text_message(6, Assistant, "Done."),
        ])
    }

    /// `read` and `outline` of a call's address with `-C 0`, `-B 1`, `-A 1`
    /// or `-C 1` print each record they print without it. With `-B 1`, `-A 1`
    /// or `-C 1`, the read prints the records of the messages around, and
    /// the outline those records or their hidden atoms. For a call with
    /// results in two messages, a range of calls and a call without a result.
    #[test]
    fn context_on_call_keeps_each_record_of_read_and_outline_of_call() {
        use crate::agent::test_support::records_left_out;
        let transcript = calls_with_results_in_two_messages_between_texts();
        let resolved = resolved("session.jsonl");
        let format = |part: &str, context: Option<HitContext>| {
            let request = typed_ref_request(&resolved, &transcript, part, context);
            let read = format_read(std::slice::from_ref(&request), None, None, options()).unwrap();
            let outline =
                format_outline_with_warnings(&request, None, options(), &[], written_at()).unwrap();
            (read, outline)
        };
        let mut left_out = Vec::new();
        let mut not_added = Vec::new();
        for part in ["m2.1", "m2.1..2", "m2.2", "m5.1"] {
            let (read, outline) = format(part, None);
            let no_messages_around = HitContext {
                before: 0,
                after: 0,
            };
            let (whole_read, whole_outline) = format(part, Some(no_messages_around));
            for (before, after) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (widened_read, widened_outline) =
                    format(part, Some(HitContext { before, after }));
                for (alone, widened) in [(&read, &widened_read), (&outline, &widened_outline)] {
                    let missing = records_left_out(alone, widened);
                    if !missing.is_empty() {
                        left_out.push(format!(
                            "{part} -B {before} -A {after}:\n{}\n{widened}",
                            missing.join("\n")
                        ));
                    }
                }
                let adds_messages = !records_left_out(&widened_read, &whole_read).is_empty()
                    && widened_outline != whole_outline;
                if (before, after) != (0, 0) && !adds_messages {
                    not_added.push(format!(
                        "{part} -B {before} -A {after}:\n{widened_read}\n{widened_outline}"
                    ));
                }
            }
        }
        let (around_m2_1, _) = format("m2.1", Some(HitContext::default()));
        assert!(
            left_out.is_empty(),
            "each record of the call's read and outline prints with the context flags:\n{}",
            left_out.join("\n\n")
        );
        assert!(
            not_added.is_empty(),
            "-B 1, -A 1 and -C 1 print the messages around that -C 0 doesn't print:\n{}",
            not_added.join("\n\n")
        );
        assert!(
            around_m2_1.ends_with(
                "\nm1 user\n| Run the checks.\nm2 hidden-tools=Bash\nm2.1 result=m3,m4\n\
                 | Bash: cargo test\n\
                 m3 call=m2.1\n| running\nm4 call=m2.1,m2.2 tool=Bash,Bash\n| passed\n| clean\n\
                 m5 hidden tools=1\n"
            ),
            "-C 1 prints m1, m2 by the read's flags beside m2.1, the results in m3 and m4, \
             and m5:\n{around_m2_1}"
        );
    }

    /// A read of a call with `-B 1`, under a budget that the message before
    /// the call doesn't fit, keeps the call and its result.
    #[test]
    fn budgeted_context_on_call_keeps_call_and_its_result() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, &"z".repeat(3_000)),
            message(
                2,
                Assistant,
                vec![call_with_id("t", "Bash", "cargo test", source(Assistant))],
            ),
            message(3, User, vec![result_for("t", "passed", source(User))]),
        ]);
        let resolved = resolved("session.jsonl");
        let request = ReadRequest {
            range: Some(MessageRange::single(2)),
            call: Some(CallRange::one(1)),
            context_around_calls: Some(HitContext {
                before: 1,
                after: 0,
            }),
            ..whole_session_request(&resolved, &transcript)
        };
        let budgeted = ProtocolOptions {
            budget: Some(600),
            ..options()
        };

        let output = format_read(std::slice::from_ref(&request), None, None, budgeted).unwrap();

        assert!(
            output.contains("\nm2.1 result=m3\n| Bash: cargo test\nm3 call=m2.1\n| passed\n")
                && output.contains(&format!(
                    "\ncontinue read refs={}:m1 ",
                    resolved.reference.canonical()
                )),
            "the read keeps the call and its result, and continues with m1:\n{output}"
        );
    }

    /// m2 launches the sub-agent `scout`, whose 20 messages of 400
    /// characters each come before m3, the call's result.
    fn call_launching_sub_agent_of_many_messages() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let scout_messages = (3..23).map(|ordinal| {
            subagent_message(
                ordinal,
                Assistant,
                vec![AgentMessagePart::Text {
                    text: "s".repeat(400),
                    source: source(Assistant),
                }],
                "Explore",
                "toolu_scout",
            )
        });
        transcript(
            [
                text_message(1, User, "Survey the repo"),
                message(
                    2,
                    Assistant,
                    vec![agent_call("toolu_scout", "scout", "Explore")],
                ),
            ]
            .into_iter()
            .chain(scout_messages)
            .chain([
                message(
                    23,
                    User,
                    vec![result_for("toolu_scout", "SCOUT_REPORT", source(User))],
                ),
                text_message(24, Assistant, "Thanks."),
            ])
            .collect(),
        )
    }

    /// A read of a call launching a sub-agent with `-C 1 --subagents`, under
    /// a budget the read of the call fits and the sub-agent's messages
    /// don't, keeps the call and its result and leaves out the sub-agent's
    /// messages.
    #[test]
    fn budgeted_context_on_call_launching_sub_agent_keeps_call_and_its_result() {
        let transcript = call_launching_sub_agent_of_many_messages();
        let resolved = resolved("session.jsonl");
        let with_subagents = |budget| ProtocolOptions {
            budget,
            subagents: true,
            ..options()
        };
        let call_alone = read_typed_ref(&transcript, "m2.1", None, with_subagents(None));
        let budget = call_alone.chars().count() + 400;
        let request =
            typed_ref_request(&resolved, &transcript, "m2.1", Some(HitContext::default()));

        let output = format_read(
            std::slice::from_ref(&request),
            None,
            None,
            with_subagents(Some(budget)),
        )
        .unwrap();

        assert!(
            output.chars().count() <= budget
                && output.contains("\n| SCOUT_REPORT\n")
                && output.contains(" over-budget=s1:m1..m20 "),
            "the read keeps the call and its result, and leaves out s1's messages:\n{output}"
        );
    }

    /// m2 runs a three-line command, m2.1, and a command of 1,500 lines,
    /// m2.2, after a text; it contains the result of each.
    fn calls_message_with_long_call_after_another() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let long_command = (1..=1_500)
            .map(|line| format!("line {line:04}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut calls = text_message(2, Assistant, "Writing.");
        calls.parts.extend([
            call_with_id("r", "Bash", "cd src\nls\npwd", source(Assistant)),
            result_for("r", "a.rs", source(User)),
            call_with_id("w", "Bash", &long_command, source(Assistant)),
            result_for("w", "written", source(User)),
        ]);
        transcript(vec![
            text_message(1, User, "Write the file."),
            calls,
            text_message(3, Assistant, "Done."),
        ])
    }

    /// A read of a call with `-C 1` that truncates the call's message names
    /// the omitted lines in its `read` record: the read of the message alone
    /// with that record's flags starts at the first omitted line, though it
    /// also shows the call and result before it that the read hides.
    #[test]
    fn context_on_call_names_omitted_lines_of_calls_message_its_recipe_reads() {
        let transcript = calls_message_with_long_call_after_another();
        let resolved = resolved("session.jsonl");
        let request =
            typed_ref_request(&resolved, &transcript, "m2.2", Some(HitContext::default()));

        let output = format_read(std::slice::from_ref(&request), None, None, options()).unwrap();

        let shown_call_lines = output
            .lines()
            .skip_while(|line| !line.starts_with("m2.2"))
            .skip(1)
            .take_while(|line| line.starts_with('|'))
            .collect::<Vec<_>>();
        let call_line = |number: usize| format!("line {number:04}");
        let shown_count = shown_call_lines.len();
        let last_is_whole = shown_call_lines
            .last()
            .is_some_and(|line| line.ends_with(&call_line(shown_count)));
        let first_omitted = call_line(shown_count + usize::from(last_is_whole));
        let recipe = output
            .lines()
            .find(|line| line.starts_with("read ref="))
            .unwrap_or_else(|| panic!("the read names the omitted lines:\n{output}"));
        let lines = atom(recipe, "lines").unwrap();
        let (first, last) = lines.split_once("..").unwrap();
        let flag = |name| atom(recipe, name) == Some("true");
        let read_alone = read_typed_ref(
            &transcript,
            "m2",
            Some(&ReadSlice::Lines(line_range(
                first.parse().unwrap(),
                last.parse().unwrap(),
            ))),
            ProtocolOptions {
                budget: None,
                tools: flag("tools"),
                tool_results: flag("tool-results"),
                thinking: flag("thinking"),
                subagents: flag("subagents"),
                ..options()
            },
        );
        let reread_first = read_alone
            .lines()
            .find_map(|line| Some(line.strip_prefix("|")?.split_once(": ")?.1.trim_start()))
            .unwrap();
        assert!(
            shown_count > 1 && reread_first == first_omitted,
            "the recipe {recipe} rereads from {first_omitted}:\n{output}\n{read_alone}"
        );
        assert!(
            read_alone.contains("  line 1500\n"),
            "the recipe rereads to the call's last line:\n{read_alone}"
        );
    }

    /// m2 runs `cargo test`; m3 contains its result and runs a two-line
    /// command of its own.
    fn result_message_with_call_of_its_own() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(vec![
            text_message(1, User, "Run the checks."),
            message(
                2,
                Assistant,
                vec![call_with_id("t", "Bash", "cargo test", source(Assistant))],
            ),
            message(
                3,
                User,
                vec![
                    result_for("t", "passed", source(User)),
                    call_with_id("f", "Bash", "cargo fmt\ncargo clippy", source(User)),
                ],
            ),
            text_message(4, Assistant, "Done."),
        ])
    }

    /// With `-C 1`, a call in a message containing the addressed call's
    /// result prints whole, as the read of the addressed call prints it.
    #[test]
    fn context_on_call_prints_call_in_its_result_message_as_read_of_call_does() {
        let transcript = result_message_with_call_of_its_own();
        let resolved = resolved("session.jsonl");
        let alone = read_typed_ref(&transcript, "m2.1", None, options());
        let request =
            typed_ref_request(&resolved, &transcript, "m2.1", Some(HitContext::default()));

        let widened = format_read(std::slice::from_ref(&request), None, None, options()).unwrap();

        let left_out = crate::agent::test_support::records_left_out(&alone, &widened);
        assert!(
            alone.contains("\nm3.1\n| Bash: cargo fmt\n|   cargo clippy\n") && left_out.is_empty(),
            "-C 1 prints each record of the call's read:\n{}\n{alone}\n{widened}",
            left_out.join("\n")
        );
    }

    /// A `--match` read of a call's address, whose only match is in the
    /// thinking of the message containing the call's result, ends with the
    /// `read` record that repeats the slice on the call's address; that read
    /// with `--thinking` shows the match.
    #[test]
    fn match_read_of_call_repeats_call_address_in_read_record_of_hidden_part_match() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            text_message(1, User, "Run the tests."),
            message(
                2,
                Assistant,
                vec![call_with_id("t", "Bash", "cargo test", source(Assistant))],
            ),
            message(
                3,
                Assistant,
                vec![
                    result_for("t", "passed", source(User)),
                    thinking("FLAKY_SENTINEL: one test retried.", source(Assistant)),
                ],
            ),
        ]);
        let slice = ReadSlice::Match {
            texts: vec!["FLAKY_SENTINEL".to_owned()],
            context: MatchContext {
                before: 3,
                after: 3,
            },
        };

        let output = read_typed_ref(&transcript, "m2.1", Some(&slice), options());

        let reference = resolved("session.jsonl").reference.canonical();
        let record = output.lines().find(|line| line.starts_with("read "));
        assert_eq!(
            record.and_then(|record| atom(record, "ref")),
            Some(format!("{reference}:m2.1").as_str()),
            "{output}"
        );
        let with_thinking = ProtocolOptions {
            thinking: true,
            ..options()
        };
        let recipe = read_typed_ref(&transcript, "m2.1", Some(&slice), with_thinking);
        assert!(
            recipe.contains(" matched-messages=1 ") && recipe.contains("| >"),
            "the read the record names shows the match:\n{recipe}"
        );
    }

    /// A sub-agent writes s1:m1 before the session's m1, which runs
    /// `cargo build`; m2 contains its result.
    fn subagent_message_before_a_call() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let mut reply = text_message(2, Assistant, "Building.");
        reply
            .parts
            .push(call_with_id("b", "Bash", "cargo build", source(Assistant)));
        transcript(vec![
            subagent_text_message(1, "scout", "SCOUT_SENTINEL"),
            reply,
            message(3, User, vec![result_for("b", "built", source(User))]),
        ])
    }

    #[test]
    fn call_ref_of_m1_reads_m1s_call_when_sub_agent_writes_before_m1() {
        let transcript = subagent_message_before_a_call();

        let call = read_typed_ref(&transcript, "m1.1", None, options());
        let lines = read_typed_ref(
            &transcript,
            "m1",
            Some(&ReadSlice::Lines(line_range(1, 1))),
            options(),
        );
        let message = read_typed_ref(&transcript, "m1", None, options());

        assert!(
            call.ends_with("\nm1.1 result=m2\n| Bash: cargo build\nm2 call=m1.1\n| built\n"),
            "m1.1 is m1's call: {call}"
        );
        let m1_has_anchor = |output: &str| {
            output
                .lines()
                .any(|line| line.starts_with("m1 ") && line.contains(" anchor="))
        };
        assert!(
            m1_has_anchor(&lines) && lines.ends_with("\n|  1: Building.\n"),
            "--lines slices m1: {lines}"
        );
        assert!(
            m1_has_anchor(&message) && !message.contains("SCOUT_SENTINEL"),
            "the anchor is m1's: {message}"
        );
    }

    /// m2 runs `cd src` and `cargo test`; sub-agent s1, writing in m2's
    /// group, runs `cd lib` and `cargo build`.
    fn subagent_call_in_group_of_a_call() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let mut own = text_message(2, Assistant, "Testing.");
        own.parts.push(call_with_id(
            "t",
            "Bash",
            "cd src\ncargo test",
            source(Assistant),
        ));
        let mut scout = subagent_text_message(3, "scout", "Building.");
        scout.parts.push(call_with_id(
            "b",
            "Bash",
            "cd lib\ncargo build",
            source(Assistant),
        ));
        transcript(vec![
            text_message(1, User, "Run the checks."),
            own,
            scout,
            text_message(4, Assistant, "Both ran."),
        ])
    }

    /// `m2 --subagents` reads m2 and s1's message of its group: m2 alone
    /// gets the one-message read's whole calls and anchor.
    #[test]
    fn read_of_own_message_with_subagents_reads_that_message_alone_as_one_message() {
        let output = read_typed_ref(
            &subagent_call_in_group_of_a_call(),
            "m2",
            None,
            ProtocolOptions {
                tools: true,
                subagents: true,
                ..options()
            },
        );

        let anchored = output
            .lines()
            .filter(|line| line.contains(" anchor="))
            .collect::<Vec<_>>();
        assert!(
            anchored.len() == 1 && anchored[0].starts_with("m2 "),
            "m2 alone carries the anchor: {output}"
        );
        assert!(
            output.contains("|   cargo test\n"),
            "m2's call shows whole: {output}"
        );
        assert!(
            output.contains("| Bash: cd lib (+1 line)\n") && !output.contains("cargo build"),
            "s1's call stays collapsed: {output}"
        );
    }

    /// Known limit: the `continue read` of an omitted m1 reads s1:m1 again
    /// after the read printed it as its hit. The record names m1's group,
    /// and that group contains the sub-agent messages written before m1.
    #[test]
    fn continue_read_of_omitted_m1_reads_again_subagent_message_printed_before_it() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            subagent_text_message(1, "scout", "SCOUT_SENTINEL"),
            text_message(2, User, &"z".repeat(3_000)),
            text_message(3, Assistant, "Done."),
        ]);
        let resolved = resolved("session.jsonl");
        let hit = ProtocolHit {
            conversation_full_ref: None,
            range: MessageRange::single(1),
            subagent: Some(1),
        };
        let with_subagents = ProtocolOptions {
            budget: Some(600),
            subagents: true,
            ..options()
        };

        let output = format_read(
            &[whole_session_request(&resolved, &transcript)],
            Some(hit),
            None,
            with_subagents,
        )
        .unwrap();
        let continued = output
            .lines()
            .find_map(|line| line.strip_prefix("continue read refs="))
            .unwrap_or_else(|| panic!("the read continues: {output}"));
        let first_ref = continued.split([',', ' ']).next().unwrap();
        let reread = read_typed_ref(
            &transcript,
            first_ref.split_once(':').unwrap().1,
            None,
            with_subagents,
        );

        assert!(
            output.contains("| SCOUT_SENTINEL\n"),
            "the read prints its hit, s1:m1: {output}"
        );
        assert!(
            first_ref.ends_with(":m1") || first_ref.contains(":m1.."),
            "the continuation names m1's group: {output}"
        );
        assert!(
            reread.contains("| SCOUT_SENTINEL\n"),
            "the continuation reads s1:m1 again: {reread}"
        );
    }

    /// m1 and m3 each run a command of two lines; m2 and m4 hold their
    /// results.
    #[test]
    fn read_of_two_calls_shows_every_line_of_each_calls_header() {
        use AgentMessageRole::{Assistant, User};
        let transcript = transcript(vec![
            message(
                1,
                Assistant,
                vec![call_with_id(
                    "a",
                    "Bash",
                    "cd src\ncargo test",
                    source(Assistant),
                )],
            ),
            message(2, User, vec![result_for("a", "ok", source(User))]),
            message(
                3,
                Assistant,
                vec![call_with_id(
                    "b",
                    "Bash",
                    "cd docs\nmdbook build",
                    source(Assistant),
                )],
            ),
            message(4, User, vec![result_for("b", "built", source(User))]),
        ]);
        let resolved = resolved("session.jsonl");
        let first_call_of = |ordinal| ReadRequest {
            range: Some(MessageRange::single(ordinal)),
            call: Some(CallRange::one(1)),
            shortened_to: None,
            context_around_calls: None,
            ..whole_session_request(&resolved, &transcript)
        };

        let output =
            format_read(&[first_call_of(1), first_call_of(3)], None, None, options()).unwrap();

        assert!(
            output.contains("\nm1.1 result=m2\n| Bash: cd src\n|   cargo test\n"),
            "{output}"
        );
        assert!(
            output.contains("\nm3.1 result=m4\n| Bash: cd docs\n|   mdbook build\n"),
            "{output}"
        );
    }

    /// A call made with a given id, and its collapsed and whole lines.
    struct CollapsedCall {
        with_id: fn(&str) -> AgentMessagePart,
        collapsed: &'static str,
        whole: &'static str,
    }

    /// A command of two lines, and an edit whose body is a diff of two
    /// lines.
    fn collapsed_calls() -> [CollapsedCall; 2] {
        [
            CollapsedCall {
                with_id: |id| {
                    call_with_id(
                        id,
                        "Bash",
                        "cd src\ncargo test",
                        source(AgentMessageRole::Assistant),
                    )
                },
                collapsed: "| Bash: cd src (+1 line)\n",
                whole: "| Bash: cd src\n|   cargo test\n",
            },
            CollapsedCall {
                with_id: |id| edit_with_id(id, source(AgentMessageRole::Assistant)),
                collapsed: "| Edit: src/lib.rs (+2 lines)\n",
                whole: "| Edit: src/lib.rs\n| -old line\n| +new line\n",
            },
        ]
    }

    /// m1 and m3 each make `call`; m2 and m4 hold their results.
    fn one_call_made_twice(call: &CollapsedCall) -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        transcript(vec![
            message(1, Assistant, vec![(call.with_id)("a")]),
            message(2, User, vec![result_for("a", "ok", source(User))]),
            message(3, Assistant, vec![(call.with_id)("b")]),
            message(4, User, vec![result_for("b", "ok", source(User))]),
        ])
    }

    #[test]
    fn call_read_alone_doesnt_repeat_collapsed_copy() {
        for call in collapsed_calls() {
            let transcript = one_call_made_twice(&call);
            let resolved = resolved("session.jsonl");
            let first_run = ReadRequest {
                range: Some(MessageRange { start: 1, end: 2 }),
                ..whole_session_request(&resolved, &transcript)
            };
            let second_call = ReadRequest {
                range: Some(MessageRange::single(3)),
                call: Some(CallRange::one(1)),
                shortened_to: None,
                context_around_calls: None,
                ..whole_session_request(&resolved, &transcript)
            };
            let with_tools = ProtocolOptions {
                tools: true,
                ..options()
            };

            let output = format_read(&[first_run, second_call], None, None, with_tools).unwrap();

            assert!(
                output.contains(&format!("\nm1.1 result=m2\n{}", call.collapsed)),
                "{output}"
            );
            assert!(
                output.contains(&format!("\nm3.1 result=m4\n{}", call.whole)),
                "{output}"
            );
        }
    }

    #[test]
    fn collapsed_call_repeats_copy_read_alone() {
        for call in collapsed_calls() {
            let transcript = one_call_made_twice(&call);
            let resolved = resolved("session.jsonl");
            let first_call = ReadRequest {
                range: Some(MessageRange::single(1)),
                call: Some(CallRange::one(1)),
                shortened_to: None,
                context_around_calls: None,
                ..whole_session_request(&resolved, &transcript)
            };
            let second_run = ReadRequest {
                range: Some(MessageRange { start: 3, end: 4 }),
                ..whole_session_request(&resolved, &transcript)
            };
            let with_tools = ProtocolOptions {
                tools: true,
                ..options()
            };

            let output = format_read(&[first_call, second_run], None, None, with_tools).unwrap();

            assert!(
                output.contains(&format!("\nm1.1 result=m2\n{}", call.whole)),
                "{output}"
            );
            assert!(output.contains("\nm3.1 result=m4 same=m1.1\n"), "{output}");
        }
    }

    /// m1 makes an edit, runs a skill with arguments, updates a plan the
    /// viewer shows as JSON, and launches two sub-agents: one with a task
    /// name and a setting its header doesn't show, one without a task name;
    /// m2 thanks.
    fn calls_with_bodies() -> AgentTranscript {
        use AgentMessageRole::{Assistant, User};
        let made = || source(Assistant);
        transcript(vec![
            message(
                1,
                Assistant,
                vec![
                    edit_with_id("e", made()),
                    call(
                        "Skill",
                        Tool::Skill,
                        json!({"skill": "review", "args": "--strict"}),
                        made(),
                    ),
                    call(
                        "update_plan",
                        Tool::Other,
                        json!({"plan": [{"step": "Ship"}]}),
                        made(),
                    ),
                    call(
                        "spawn_agent",
                        Tool::Agent,
                        json!({
                            "description": "scout",
                            "prompt": "List the modules.",
                            "launch": {"fork_turns": "none", "service_tier": "flex"}
                        }),
                        made(),
                    ),
                    call(
                        "spawn_agent",
                        Tool::Agent,
                        json!({
                            "prompt": "Map the cache.",
                            "launch": {"agent_type": "explorer", "fork_turns": "all"}
                        }),
                        made(),
                    ),
                ],
            ),
            text_message(2, User, "thanks"),
        ])
    }

    #[test]
    fn read_of_one_message_or_call_shows_each_calls_body_and_read_of_several_counts_its_lines() {
        let transcript = calls_with_bodies();
        let with_tools = ProtocolOptions {
            tools: true,
            ..options()
        };
        let one_message = read(&transcript, Some(MessageRange::single(1)), with_tools);
        let several = read(
            &transcript,
            Some(MessageRange { start: 1, end: 2 }),
            with_tools,
        );
        let resolved = resolved("session.jsonl");
        let edit_alone = format_read(
            &[ReadRequest {
                range: Some(MessageRange::single(1)),
                call: Some(CallRange::one(1)),
                shortened_to: None,
                context_around_calls: None,
                ..whole_session_request(&resolved, &transcript)
            }],
            None,
            None,
            options(),
        )
        .unwrap();

        let calls_of = |output: &str| {
            output
                .split_once("\nm1.1")
                .map(|(_, calls)| format!("m1.1{calls}"))
                .unwrap_or_default()
        };
        assert_eq!(
            calls_of(&one_message),
            concat!(
                "m1.1\n| Edit: src/lib.rs\n| -old line\n| +new line\n",
                "m1.2\n| Skill: review\n| --strict\n",
                "m1.3\n| tool update_plan input_keys=plan\n| {\n| \"plan\": [\n| {\n| \"step\": \"Ship\"\n| }\n| ]\n| }\n",
                "m1.4\n| spawn_agent: scout\n| service_tier: flex\n| List the modules.\n",
                "m1.5\n| spawn_agent (explorer) · fork\n| Map the cache.\n",
            ),
            "{one_message}"
        );
        assert!(
            calls_of(&several).starts_with(concat!(
                "m1.1\n| Edit: src/lib.rs (+2 lines)\n",
                "m1.2\n| Skill: review (+1 line)\n",
                "m1.3\n| tool update_plan input_keys=plan (+7 lines)\n",
                "m1.4\n| spawn_agent: scout (+1 line)\n| List the modules.\n",
                "m1.5\n| spawn_agent (explorer) · fork\n| Map the cache.\n",
            )),
            "{several}"
        );
        assert!(
            edit_alone.ends_with("\nm1.1\n| Edit: src/lib.rs\n| -old line\n| +new line\n"),
            "{edit_alone}"
        );
    }

    /// m1 holds text, a command of two lines and a long command of one line,
    /// m1.2: lines 1 to 4 of a read of m1.
    #[test]
    fn truncated_call_read_names_its_over_budget_lines_as_read_of_its_message_numbers_them() {
        use AgentMessageRole::{Assistant, User};
        let long_command = format!("cargo clippy {}", "--warn unused ".repeat(60));
        let mut reply = text_message(1, Assistant, "Running the checks.");
        reply.parts.extend([
            call_with_id("a", "Bash", "cd src\ncargo test", source(Assistant)),
            call_with_id("b", "Bash", &long_command, source(Assistant)),
        ]);
        let transcript = transcript(vec![
            reply,
            message(2, User, vec![result_for("a", "ok", source(User))]),
            message(3, User, vec![result_for("b", "clean", source(User))]),
        ]);
        let resolved = resolved("session.jsonl");
        let flags = "tools=true tool-results=true thinking=false subagents=false";

        let truncated = read_call(
            &transcript,
            1,
            2,
            ProtocolOptions {
                budget: Some(500),
                ..options()
            },
        )
        .unwrap();
        let reread = format_read(
            &[ReadRequest {
                range: Some(MessageRange::single(1)),
                ..whole_session_request(&resolved, &transcript)
            }],
            None,
            Some(&ReadSlice::Lines(line_range(4, 4))),
            ProtocolOptions {
                tools: true,
                tool_results: true,
                ..options()
            },
        )
        .unwrap();

        let reference = resolved.reference.canonical();
        assert!(
            truncated.contains(&format!(
                "\nm1 over-budget lines=4..4\nread ref={reference}:m1 lines=4..4 {flags}\n"
            )),
            "{truncated}"
        );
        assert!(
            reread.contains("\nm1.2 result=m3\n|  4: Bash: cargo clippy --warn unused "),
            "{reread}"
        );
    }

    #[test]
    fn read_of_call_past_its_messages_calls_is_out_of_range() {
        let error = read_call(&two_calls_and_their_results(), 1, 3, options()).unwrap_err();

        assert!(
            matches!(
                &error,
                crate::error::AppError::Agent(AgentError {
                    kind: AgentErrorKind::OutOfRange,
                    ..
                })
            ),
            "{error}"
        );
    }

    /// The scout's text is its m1, and its m2.1 its call, answered in its m3.
    #[test]
    fn read_of_one_message_or_one_call_shows_it_whoever_wrote_it() {
        let transcript = session_with_a_scout();

        let message = read(&transcript, Some(MessageRange::single(3)), options());
        let call = read_call(&transcript, 4, 1, options()).unwrap();

        assert!(message.contains(" policy=text+subagents "), "{message}");
        assert!(message.contains("\ns1:m1 anchor="), "{message}");
        assert!(message.ends_with("\n| Reading the tree.\n"), "{message}");
        assert!(
            call.ends_with("\ns1:m2.1 result=s1:m3\n| Bash: ls\ns1:m3 call=s1:m2.1\n| a.rs\n"),
            "{call}"
        );
    }

    /// Eight lines of sub-agent `label`'s `n`th finding.
    fn finding(label: &str, n: usize) -> String {
        (1..=8)
            .map(|line| format!("{label} finding {n}, line {line} of the review"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The session's m1, sub-agents s1 and s2 writing in turn after it and
    /// after m2, then m3.
    fn session_with_two_reviews() -> AgentTranscript {
        use crate::agent::test_support::subagent_text_message;
        transcript(vec![
            text_message(1, AgentMessageRole::User, "Review the branch."),
            subagent_text_message(2, "a", &finding("a", 1)),
            subagent_text_message(3, "b", &finding("b", 1)),
            text_message(4, AgentMessageRole::Assistant, "Both reviews are running."),
            subagent_text_message(5, "a", &finding("a", 2)),
            subagent_text_message(6, "b", &finding("b", 2)),
            text_message(7, AgentMessageRole::Assistant, "Both reviews finished."),
        ])
    }

    /// `--hit s1:m1..m2` keeps s1's messages first, not s2's written
    /// between them.
    #[test]
    fn subagent_hit_keeps_that_subagents_messages_first() {
        let transcript = session_with_two_reviews();
        let resolved = resolved("session.jsonl");
        let request = whole_session_request(&resolved, &transcript);
        let hit = ProtocolHit {
            conversation_full_ref: None,
            range: MessageRange { start: 2, end: 5 },
            subagent: Some(1),
        };
        let options = ProtocolOptions {
            budget: Some(1_000),
            subagents: true,
            ..options()
        };

        let output = format_read(std::slice::from_ref(&request), Some(hit), None, options).unwrap();

        for kept in ["a finding 1, line 8", "a finding 2, line 8"] {
            assert!(output.contains(kept), "the read keeps {kept:?}:\n{output}");
        }
        for left_out in ["b finding 1", "b finding 2"] {
            assert!(
                !output.contains(left_out),
                "the read leaves out {left_out:?}:\n{output}"
            );
        }
    }
}
