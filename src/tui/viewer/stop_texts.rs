//! The texts the viewer's search covers: each displayed entry's search
//! texts, the texts the session cache stores for the session list, each
//! with the block it comes from and its origin, in reading order.

use super::{ParsedConversation, drawn_block_order};
use crate::history::parser::search_parts_by_block;
use crate::log_entry::{ContentBlock, LogEntry, TextSource, Tool, UserContent};
use crate::search::SearchOrigin;
use std::collections::HashMap;

/// The kind of block a search text comes from, as the viewer draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StopBlockKind {
    /// A prompt, a reply, a task report or a metadata row.
    Text,
    Call,
    Result,
    Thinking,
}

/// A search text's block: the entry's index among the displayed entries,
/// and the block's index in the entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StopPlace {
    pub entry_index: usize,
    pub block_index: usize,
}

impl StopPlace {
    /// The first place of the entry at `entry_index`.
    pub fn first_of(entry_index: usize) -> Self {
        Self {
            entry_index,
            block_index: 0,
        }
    }
}

/// One search text of the open session, whitespace normalised within each
/// line, each line ending at a line feed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopText {
    pub place: StopPlace,
    pub kind: StopBlockKind,
    pub origin: SearchOrigin,
    pub text: String,
}

/// The search texts of a conversation, in reading order: entry by entry,
/// and within an entry in the order the viewer draws its blocks.
#[derive(Clone, Debug, Default)]
pub struct StopTexts {
    texts: Vec<StopText>,
    /// The tool of each call, by its id: a result's origin is its call's.
    call_tools: HashMap<String, Tool>,
}

impl StopTexts {
    pub fn of(conversation: &ParsedConversation) -> Self {
        let mut texts = Self::default();
        texts.rebuild_from(conversation, 0);
        texts
    }

    /// Build the texts of the entries from `first_changed` on again from
    /// `conversation`, as a tail replaced them.
    pub fn rebuild_from(&mut self, conversation: &ParsedConversation, first_changed: usize) {
        let kept = self
            .texts
            .partition_point(|text| text.place.entry_index < first_changed);
        self.texts.truncate(kept);
        let Self { texts, call_tools } = self;
        let changed = &conversation.entries[conversation
            .entries
            .partition_point(|parsed| parsed.entry_index < first_changed)..];
        let mut sourced = Vec::new();
        for parsed in changed {
            for (block_index, text) in search_parts_by_block(&parsed.entry) {
                if let TextSource::Call { call_id, tool } = &text.source {
                    call_tools.insert(call_id.clone(), *tool);
                }
                sourced.push((parsed, block_index, text));
            }
        }
        for (parsed, block_index, sourced_text) in sourced {
            let text = normalised_lines(&sourced_text.text);
            if text.is_empty() {
                continue;
            }
            let origin = match &sourced_text.source {
                TextSource::Said => SearchOrigin::Said,
                TextSource::Call { tool, .. } => SearchOrigin::of_call(*tool),
                TextSource::Result { call_id } => {
                    SearchOrigin::of_result(call_tools.get(call_id).copied())
                }
            };
            texts.push(StopText {
                place: StopPlace {
                    entry_index: parsed.entry_index,
                    block_index,
                },
                kind: block_kind(&parsed.entry, block_index),
                origin,
                text,
            });
        }
        texts[kept..].sort_by_key(|text| {
            (
                text.place.entry_index,
                drawn_rank(
                    conversation_entry(changed, text.place.entry_index),
                    text.kind,
                ),
                text.place.block_index,
            )
        });
    }

    pub fn texts(&self) -> &[StopText] {
        &self.texts
    }

    /// Each text with its origin, in reading order.
    pub fn origins_and_texts(&self) -> impl Iterator<Item = (SearchOrigin, &str)> + Clone {
        self.texts
            .iter()
            .map(|text| (text.origin, text.text.as_str()))
    }
}

fn conversation_entry(entries: &[super::RenderableEntry], entry_index: usize) -> &LogEntry {
    let position = entries
        .binary_search_by_key(&entry_index, |parsed| parsed.entry_index)
        .expect("a text's entry is among the entries it was built from");
    &entries[position].entry
}

/// The kind of the block at `block_index` of `entry`.
fn block_kind(entry: &LogEntry, block_index: usize) -> StopBlockKind {
    let block = match entry {
        LogEntry::User {
            message:
                crate::log_entry::UserMessage {
                    content: UserContent::Blocks(blocks),
                    ..
                },
            ..
        } => blocks.get(block_index),
        LogEntry::Assistant { message, .. } => message.content.get(block_index),
        _ => None,
    };
    match block {
        Some(ContentBlock::ToolUse { .. }) => StopBlockKind::Call,
        Some(ContentBlock::ToolResult { .. }) => StopBlockKind::Result,
        Some(ContentBlock::Thinking { .. }) => StopBlockKind::Thinking,
        _ => StopBlockKind::Text,
    }
}

/// The place the viewer draws a block of `kind` among `entry`'s blocks
/// ([`drawn_block_order`]); after them for a kind the entry doesn't draw.
fn drawn_rank(entry: &LogEntry, kind: StopBlockKind) -> usize {
    let order = drawn_block_order(entry);
    order
        .iter()
        .position(|drawn| *drawn == kind)
        .unwrap_or(order.len())
}

/// `text` without terminal codes, each run of whitespace within a line one
/// space, each run containing a line break one line feed, and without
/// whitespace at either end: the list's normalisation, lines kept.
pub(crate) fn normalised_lines(text: &str) -> String {
    let text = crate::agent::sanitize::without_terminal_codes(text);
    let mut normalised = String::with_capacity(text.len());
    let mut pending: Option<char> = None;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if ch == '\n' {
                pending = Some('\n');
            } else if pending.is_none() {
                pending = Some(' ');
            }
            continue;
        }
        if let Some(space) = pending.take()
            && !normalised.is_empty()
        {
            normalised.push(space);
        }
        normalised.push(ch);
    }
    normalised
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalised_lines_keep_line_breaks_and_collapse_other_whitespace() {
        assert_eq!(
            normalised_lines("  a \t b \n\n  c\u{1b}[2m d \r\n"),
            "a b\nc d"
        );
    }
}
