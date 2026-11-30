use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::duration::elapsed;
use crate::log_entry::{ContentBlock, LogEntry, Tool, ToolSummaryPhrase, UserContent};
use crate::tool_format;
use crate::tui::theme::Rgb;

use super::calls::{
    CallRanges, EntryToolBlock, Lanes, RenderedToolBlock, ToolBlock, entry_tool_blocks,
    later_results,
};
use super::connectors::lane_color;
use super::ledger::{LedgerRow, NameCol, RowContent, push_row, wrap_row};
use super::links::ConversationLinks;
use super::style::{USER_LABEL, assistant_label};
use super::timing::TimingSlot;
use super::tools::{
    ToolCallRenderSpec, ToolOutputKind, ToolResultRenderSpec, make_tool_output_id,
    render_tool_call, render_tool_result,
};
use super::*;

/// Who made the calls a run collapses, and — for an agent — the name its
/// entries give it. Only an agent run has an agent.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum RunAuthor {
    Agent(Option<String>),
    User,
}

pub(super) struct PendingToolSummary {
    pub(super) id: ToolOutputId,
    pub(super) first_entry_index: usize,
    pub(super) first_parsed_idx: usize,
    pub(super) last_parsed_idx: usize,
    pub(super) author: RunAuthor,
    pub(super) parent_id: Option<String>,
    /// Raw timestamp of the entry that opened the run; it also fills the
    /// stamp column.
    pub(super) started_at: Option<String>,
    /// Raw timestamp of the last absorbed entry that carried one.
    pub(super) ended_at: Option<String>,
    pub(super) summary: ToolActivitySummary,
}

impl PendingToolSummary {
    /// The run one entry opens on its own, before any later entry extends it.
    pub(super) fn opening(
        author: RunAuthor,
        entry_index: usize,
        parsed_idx: usize,
        parent_id: Option<&str>,
        timestamp: Option<&str>,
        summary: ToolActivitySummary,
    ) -> Self {
        Self {
            id: make_tool_summary_output_id(entry_index, parent_id),
            first_entry_index: entry_index,
            first_parsed_idx: parsed_idx,
            last_parsed_idx: parsed_idx,
            author,
            parent_id: parent_id.map(str::to_string),
            started_at: timestamp.map(str::to_string),
            ended_at: timestamp.map(str::to_string),
            summary,
        }
    }

    /// True when `candidate` collapses into this run rather than opening its
    /// own: a run holds one author's calls under one label.
    pub(super) fn extends(&self, candidate: &Self) -> bool {
        self.author == candidate.author && self.parent_id == candidate.parent_id
    }

    /// The label the run collapses under, and the colour it prints in: the
    /// user's own, or the agent's for the entries the run holds.
    pub(super) fn label(&self, links: &ConversationLinks) -> Cow<'_, str> {
        match (&self.author, self.parent_id.as_deref()) {
            (_, Some(parent)) => Cow::Owned(links.label(parent)),
            (RunAuthor::User, None) => Cow::Borrowed(USER_LABEL),
            (RunAuthor::Agent(agent), None) => assistant_label(None, agent.as_deref()),
        }
    }

    pub(super) fn label_color(&self) -> Rgb {
        match self.author {
            RunAuthor::User => th().text_primary,
            RunAuthor::Agent(_) => th().accent_dim,
        }
    }

    /// True when an entry of results alone from `parent_id` belongs to this
    /// run: an agent's run absorbs the results its own calls receive. A
    /// user's command carries its result in the entry that opened its run.
    pub(super) fn absorbs_results_from(&self, parent_id: Option<&str>) -> bool {
        matches!(self.author, RunAuthor::Agent(_)) && self.parent_id.as_deref() == parent_id
    }

    /// Extend the run to the entry at `parsed_idx`. An entry without a
    /// timestamp leaves the recorded end where it is, so the run still ends
    /// at the last entry that was stamped.
    pub(super) fn absorb(&mut self, parsed_idx: usize, timestamp: Option<&str>) {
        self.last_parsed_idx = parsed_idx;
        if let Some(timestamp) = timestamp {
            self.ended_at = Some(timestamp.to_string());
        }
    }
}

/// A run's tool activity, counted by kind.
#[derive(Default)]
pub(super) struct ToolActivitySummary {
    counts: HashMap<Tool, usize>,
}

impl ToolActivitySummary {
    fn add_calls(&mut self, tool: Tool, count: usize) {
        *self.counts.entry(tool.summary_kind()).or_default() += count;
    }

    pub(super) fn count_of(&self, tool: Tool) -> usize {
        self.counts
            .get(&tool.summary_kind())
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn merge(&mut self, other: Self) {
        for (tool, count) in other.counts {
            *self.counts.entry(tool).or_default() += count;
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.counts.values().all(|count| *count == 0)
    }

    pub(super) fn sentence(&self) -> String {
        let mut counted = self
            .counts
            .iter()
            .filter(|(_, count)| **count > 0)
            .map(|(tool, count)| (tool.summary_phrase(), *count))
            .collect::<Vec<_>>();
        counted.sort_by_key(|(phrase, _)| phrase.order);

        let parts = counted
            .into_iter()
            .map(|(phrase, count)| summary_item(&phrase, count))
            .collect::<Vec<_>>();
        capitalize_first(parts.join(", "))
    }
}

fn capitalize_first(text: String) -> String {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return text;
    };
    first.to_uppercase().chain(chars).collect()
}

fn summary_item(phrase: &ToolSummaryPhrase, count: usize) -> String {
    let noun = if count == 1 {
        phrase.noun
    } else {
        phrase.plural_noun
    };
    format!("{} {count} {noun}", phrase.verb)
}

/// One run's summary row: its sentence under the run's label.
pub(super) struct SummaryRowSpec<'a> {
    pub label: &'a str,
    pub label_color: Rgb,
    pub dimmed: bool,
    pub timing: TimingSlot<'a>,
    pub text: &'a str,
    pub content_width: usize,
    /// The run's id, on every row the summary row wraps to, so hover and
    /// click cover all of them; `None` where the summary row toggles nothing.
    pub tool_output_id: Option<&'a ToolOutputId>,
}

/// Render the run's summary row, wrapped at the content width.
pub(super) fn render_tool_activity_summary(
    lines: &mut Vec<RenderedLine>,
    spec: &SummaryRowSpec<'_>,
) {
    let SummaryRowSpec {
        label,
        label_color,
        dimmed,
        timing,
        text,
        content_width,
        tool_output_id,
    } = *spec;
    let continuation = timing.continuation();
    for (i, row) in wrap_row(text, content_width).into_iter().enumerate() {
        let name = if i == 0 {
            NameCol::Label {
                text: label,
                color: label_color,
                bold: false,
                dimmed,
            }
        } else {
            NameCol::BlankPlain
        };
        let content = RowContent::wrapped(
            vec![(
                row.text,
                LineStyle {
                    fg: Some(th().tool_text),
                    dimmed: true,
                    ..Default::default()
                },
            )],
            row.wrap,
        );
        push_row(
            lines,
            LedgerRow {
                timing: if i == 0 { timing } else { continuation },
                name,
                separator_dimmed: dimmed,
                tool_output_id,
                clickable: tool_output_id.is_some(),
            },
            content,
        );
    }
}

/// The run-row activity in `blocks`: every call, a shell call once per
/// command, plus every result carrying a tool name of its own. A result
/// answering a call counts nothing — the call above it is already counted.
pub(super) fn summarize_tool_activity(blocks: &[ContentBlock]) -> ToolActivitySummary {
    let mut summary = ToolActivitySummary::default();
    for block in blocks {
        match block {
            ContentBlock::ToolUse { tool, input, .. } => {
                summary.add_calls(*tool, tool_format::counted_calls(*tool, input));
            }
            ContentBlock::ToolResult {
                standalone_tool_name: Some(_),
                ..
            } => summary.add_calls(Tool::ResultReceipt, 1),
            _ => {}
        }
    }
    summary
}

/// True when the entry at `entry_index` contains calls and thinking `options`
/// hides, and nothing else.
fn assistant_blocks_are_tool_only(
    blocks: &[ContentBlock],
    entry_index: usize,
    options: &RenderOptions,
) -> bool {
    blocks.iter().enumerate().all(|(block_index, block)| {
        matches!(block, ContentBlock::ToolUse { .. })
            || (matches!(block, ContentBlock::Thinking { .. })
                && !options.shows_thinking_block(entry_index, block_index))
    })
}

/// An assistant entry holding only calls, which opens a run under the agent it
/// names or extends the open one.
pub(super) struct ToolOnlyReply<'a> {
    pub parent_id: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub timestamp: Option<&'a str>,
    pub summary: ToolActivitySummary,
}

pub(super) fn tool_only_assistant_summary<'a>(
    entry: &'a LogEntry,
    entry_index: usize,
    options: &RenderOptions,
) -> Option<ToolOnlyReply<'a>> {
    let LogEntry::Assistant {
        message,
        agent,
        timestamp,
        parent_tool_use_id,
        ..
    } = entry
    else {
        return None;
    };

    if parent_tool_use_id.is_some() && !options.shows_thinking_entry(entry_index) {
        return None;
    }
    if message.content.is_empty()
        || !assistant_blocks_are_tool_only(&message.content, entry_index, options)
    {
        return None;
    }

    let summary = summarize_tool_activity(&message.content);
    (!summary.is_empty()).then_some(ToolOnlyReply {
        parent_id: parent_tool_use_id.as_deref(),
        agent: agent.as_deref(),
        timestamp: timestamp.as_deref(),
        summary,
    })
}

/// The run a user entry of tool blocks belongs to.
pub(super) enum UserToolEntry<'a> {
    /// It opens a run of its own, under `author`, for the activity it holds.
    Opens {
        author: RunAuthor,
        parent_id: Option<&'a str>,
        timestamp: Option<&'a str>,
        summary: ToolActivitySummary,
    },
    /// It holds only results answering calls `parent_id` made before it, so
    /// it belongs to the run those calls opened.
    AnswersOpenRun { parent_id: Option<&'a str> },
}

/// The run `entry` belongs to; `None` unless it is a user entry of tool blocks
/// alone.
///
/// Tested in order: an entry holding calls is the user's own run; an entry
/// holding a result the agent received without calling opens the agent's;
/// results alone answer the run already open.
pub(super) fn classify_user_tool_entry<'a>(
    entry: &'a LogEntry,
    entry_index: usize,
    options: &RenderOptions,
    session_agent: Option<&str>,
) -> Option<UserToolEntry<'a>> {
    let LogEntry::User {
        timestamp,
        parent_tool_use_id,
        ..
    } = entry
    else {
        return None;
    };
    let blocks = user_tool_blocks(entry, entry_index, options)?;
    let summary = summarize_tool_activity(blocks);

    let author = if blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
    {
        RunAuthor::User
    } else if summary.count_of(Tool::ResultReceipt) > 0 {
        // The entry names no agent, so the run borrows the session's.
        RunAuthor::Agent(session_agent.map(str::to_string))
    } else {
        return Some(UserToolEntry::AnswersOpenRun {
            parent_id: parent_tool_use_id.as_deref(),
        });
    };

    Some(UserToolEntry::Opens {
        author,
        parent_id: parent_tool_use_id.as_deref(),
        timestamp: timestamp.as_deref(),
        summary,
    })
}

/// The blocks of a user entry that holds tool calls and results and nothing
/// else, or `None` for any other entry.
fn user_tool_blocks<'a>(
    entry: &'a LogEntry,
    entry_index: usize,
    options: &RenderOptions,
) -> Option<&'a [ContentBlock]> {
    let LogEntry::User {
        message,
        parent_tool_use_id,
        ..
    } = entry
    else {
        return None;
    };
    if parent_tool_use_id.is_some() && !options.shows_thinking_entry(entry_index) {
        return None;
    }
    let UserContent::Blocks(blocks) = &message.content else {
        return None;
    };
    let is_tool_only = !blocks.is_empty()
        && blocks.iter().all(|block| {
            matches!(
                block,
                ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
            )
        });
    is_tool_only.then_some(blocks.as_slice())
}

fn render_summary_group_details(
    lines: &mut Vec<RenderedLine>,
    calls: &mut Vec<CallRange>,
    entries: &[RenderableEntry],
    links: &ConversationLinks,
    pending: &PendingToolSummary,
    options: &RenderOptions,
) {
    let mut rendered_any = false;
    let lanes = Lanes::of(
        run_tool_blocks(entries, pending).map(|entry_block| entry_block.block),
        links,
    );
    let mut call_ranges = CallRanges::new(&lanes);
    let pad_timing = TimingSlot::from_show_timing(options.show_timing);
    let parent_id = pending.parent_id.as_deref();
    let label = pending.label(links);
    let label_color = pending.label_color();
    for EntryToolBlock {
        parsed,
        block_index,
        block,
    } in run_tool_blocks(entries, pending)
    {
        let location = BlockLocation {
            entry_index: parsed.entry_index,
            block_index,
        };
        match block {
            ToolBlock::Call {
                id,
                name,
                tool,
                input,
            } => {
                let start_line = start_block(lines, &mut rendered_any);
                let output_id = make_tool_output_id(
                    parsed.entry_index,
                    parent_id,
                    block_index,
                    ToolOutputKind::ToolCall,
                    Some(id),
                );
                let expanded = options.expanded_tool_outputs.contains(&output_id);
                render_tool_call(
                    lines,
                    &ToolCallRenderSpec {
                        name,
                        tool,
                        input,
                        label: &label,
                        label_color,
                        dimmed: true,
                        tool_word_color: lane_color(call_ranges.lane(id)),
                        content_width: options.content_width,
                        timing: pad_timing,
                        tool_display: ToolDisplayMode::Truncated,
                        tool_output_id: &output_id,
                        expanded,
                    },
                );
                call_ranges.record(RenderedToolBlock {
                    kind: ToolOutputKind::ToolCall,
                    tool_use_id: id,
                    area: CallArea {
                        id: output_id,
                        location,
                        start_line,
                        end_line: lines.len(),
                    },
                });
            }
            ToolBlock::Result {
                tool_use_id,
                content,
                standalone_tool_name,
            } => {
                let Some(content_str) = links.result_text(tool_use_id, content) else {
                    continue;
                };
                let start_line = start_block(lines, &mut rendered_any);
                let output_id = make_tool_output_id(
                    parsed.entry_index,
                    parent_id,
                    block_index,
                    ToolOutputKind::ToolResult,
                    Some(tool_use_id),
                );
                let expanded = options.expanded_tool_outputs.contains(&output_id);
                let answers = links.shown_answers(tool_use_id);
                render_tool_result(
                    lines,
                    &ToolResultRenderSpec {
                        text: &content_str,
                        standalone_tool_name,
                        answers: answers.as_deref(),
                        dimmed: false,
                        content_width: options.content_width,
                        timing: pad_timing,
                        tool_display: ToolDisplayMode::Truncated,
                        tool_output_id: &output_id,
                        expanded,
                    },
                );
                call_ranges.record(RenderedToolBlock {
                    kind: ToolOutputKind::ToolResult,
                    tool_use_id,
                    area: CallArea {
                        id: output_id,
                        location,
                        start_line,
                        end_line: lines.len(),
                    },
                });
            }
        }
    }
    calls.extend(call_ranges.into_calls());
}

/// Separate the next block of an expanded run from the block rendered before
/// it, and return the block's first row.
fn start_block(lines: &mut Vec<RenderedLine>, rendered_any: &mut bool) -> usize {
    if *rendered_any {
        push_separator(lines);
    }
    *rendered_any = true;
    lines.len()
}

/// The tool calls and results of the run in file order: the blocks of every
/// entry the run absorbed that shares its parent, then each result a later
/// entry holds for one of the run's calls. A result arrives after its run
/// when another agent's entry ended the run between the call and its result.
fn run_tool_blocks<'a>(
    entries: &'a [RenderableEntry],
    pending: &'a PendingToolSummary,
) -> impl Iterator<Item = EntryToolBlock<'a>> + 'a {
    let parent_id = pending.parent_id.as_deref();
    let absorbed: Vec<_> = entry_tool_blocks(
        &entries[pending.first_parsed_idx..=pending.last_parsed_idx],
        parent_id,
    )
    .collect();
    let mut unanswered: HashSet<&str> = absorbed
        .iter()
        .filter_map(|entry_block| match entry_block.block {
            ToolBlock::Call { id, .. } => Some(id),
            ToolBlock::Result { .. } => None,
        })
        .collect();
    for entry_block in &absorbed {
        if let ToolBlock::Result { tool_use_id, .. } = entry_block.block {
            unanswered.remove(tool_use_id);
        }
    }
    let late = later_results(
        &entries[pending.last_parsed_idx + 1..],
        parent_id,
        unanswered,
    );
    absorbed.into_iter().chain(late)
}

/// How long a run took, from the entry that opened it to the last absorbed
/// entry that carried a timestamp. `None` when either end is missing or is
/// not an RFC 3339 timestamp, or when the end precedes the start.
fn format_run_duration(started_at: Option<&str>, ended_at: Option<&str>) -> Option<String> {
    elapsed(started_at, ended_at).map(|duration| format_coarse_duration(duration.as_secs()))
}

/// Whole units, truncated: `1h 5m` from an hour, `2m` from a minute, `40s`
/// below that.
pub(crate) fn format_coarse_duration(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes >= 60 {
        return format!("{}h {}m", minutes / 60, minutes % 60);
    }
    if minutes >= 1 {
        return format!("{minutes}m");
    }
    format!("{seconds}s")
}

/// What the run did, how long it took, and whether its calls are listed
/// below it.
fn summary_row_text(pending: &PendingToolSummary, expanded: bool, show_timing: bool) -> String {
    let mut text = pending.summary.sentence();
    if show_timing
        && let Some(duration) =
            format_run_duration(pending.started_at.as_deref(), pending.ended_at.as_deref())
    {
        text.push_str(" · ");
        text.push_str(&duration);
    }
    if expanded {
        text.push_str(" (expanded):");
    }
    text
}

pub(super) fn flush_tool_summary(
    rendered: &mut RenderedConversation,
    pending: &mut Option<PendingToolSummary>,
    entries: &[RenderableEntry],
    links: &ConversationLinks,
    options: &RenderOptions,
) {
    let Some(pending) = pending.take() else {
        return;
    };

    let start_line = rendered.lines.len();
    let label = pending.label(links);
    let ts = if options.show_timing {
        pending
            .started_at
            .as_deref()
            .and_then(|started_at| format_timestamp(started_at, options.zone))
    } else {
        None
    };
    let timing = match ts.as_deref() {
        Some(ts) => TimingSlot::Stamp(ts),
        None => TimingSlot::Disabled,
    };
    // The rows the summary row wraps to are the only rows carrying the run's
    // id, collapsed or expanded, so hovering it highlights the summary row
    // alone and clicking it toggles the run; the detail rows keep their own
    // ids for their own toggles.
    let expanded = options.expanded_tool_outputs.contains(&pending.id);
    render_tool_activity_summary(
        &mut rendered.lines,
        &SummaryRowSpec {
            label: &label,
            label_color: pending.label_color(),
            dimmed: pending.parent_id.is_some(),
            timing,
            text: &summary_row_text(&pending, expanded, options.show_timing),
            content_width: options.content_width,
            tool_output_id: Some(&pending.id),
        },
    );
    if expanded {
        render_summary_group_details(
            &mut rendered.lines,
            &mut rendered.calls,
            entries,
            links,
            &pending,
            options,
        );
    }

    push_separator(&mut rendered.lines);
    rendered
        .messages
        .extend(message_range_excluding_trailing_blank(
            &rendered.lines,
            start_line,
            rendered.lines.len(),
            pending.first_entry_index,
        ));
}

#[cfg(test)]
mod tests {
    use super::{format_coarse_duration, format_run_duration};

    #[test]
    fn durations_read_in_whole_truncated_units() {
        assert_eq!(format_coarse_duration(0), "0s");
        assert_eq!(format_coarse_duration(59), "59s");
        assert_eq!(format_coarse_duration(60), "1m");
        assert_eq!(format_coarse_duration(119), "1m");
        assert_eq!(format_coarse_duration(3600), "1h 0m");
        assert_eq!(format_coarse_duration(3900), "1h 5m");
    }

    #[test]
    fn run_ending_before_it_starts_has_no_duration() {
        assert_eq!(
            format_run_duration(Some("2026-02-04T12:32:10Z"), Some("2026-02-04T12:30:00Z")),
            None
        );
    }

    #[test]
    fn run_missing_or_unparsable_timestamps_has_no_duration() {
        let stamp = "2026-02-04T12:30:00Z";
        assert_eq!(format_run_duration(None, Some(stamp)), None);
        assert_eq!(format_run_duration(Some(stamp), None), None);
        assert_eq!(format_run_duration(Some("yesterday"), Some(stamp)), None);
    }
}
