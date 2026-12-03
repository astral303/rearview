//! Each listed session's search texts, read from the session cache into
//! memory, so a search of the list scans memory instead of reading the
//! cache. The read normalises each text's whitespace as the parse does: a
//! row read from the cache then shows the context line a parsed row shows.

use super::raw::{LineBreaks, SearchedText, holds_character_lowercasing_to_ascii};
use super::stops::LinedText;
use crate::agent::refs::MessageRange;
use crate::error::Result;
use crate::history::Conversation;
use crate::history::message_texts::PADDED_MESSAGE_SEPARATOR;
use crate::history::parser::push_whitespace_normalized_with_line_breaks;
use crate::history::sqlite_cache::{
    CachedSession, CopyKey, CopyMiss, CopyRead, HeldCopy, ReadOrder, ScannedCopy, ScannedRow,
    SearchField, SessionKey, StoredAppend, TextVisitor, is_one_numbering,
    scan_search_texts_in_waves,
};
use crate::search::SearchOrigin;
use crate::time_filter::TimeFilter;
use rayon::prelude::*;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::ops::{ControlFlow, Range};
use std::sync::Arc;

/// One session's search texts, read from the session cache with whitespace
/// normalised: the dialogue, then sub-agents' text, the sub-agent metadata,
/// and thinking and tool calls. Each field contains the text outside every
/// message, then each message's texts in message order, each after a
/// separator as `full_text` lays out its parts. The title and the summary
/// are the row's (see [`Conversation::title_and_summary_texts`]).
pub struct SessionSearchTexts {
    joined: Arc<str>,
    /// Each text's byte range in `joined`.
    texts: Box<[Range<usize>]>,
    /// The length of the dialogue at the start of `joined`.
    dialogue_len: usize,
    /// The generation of the copy the texts were read from.
    copy_generation: i64,
    /// Each text's placement in its field group, by its position in `texts`.
    placements: Box<[Placement]>,
    /// Each text's origin, by its position in `texts`.
    origins: Box<[SearchOrigin]>,
    /// For each text, by its position in `texts`, whether its words follow
    /// the exact path ([`holds_character_lowercasing_to_ascii`]), computed
    /// when the texts are read, not at each search.
    words_need_exact_path: Box<[bool]>,
    /// The line breaks whitespace normalisation turned into spaces: each
    /// space's offset from its text's start, the texts' breaks in their
    /// order.
    line_breaks: Box<[u32]>,
    /// The position in `texts` of each text containing a line break, with
    /// the index of its first break in `line_breaks`, in position order. A
    /// text without a line break doesn't have an entry.
    broken_texts: Box<[(u32, u32)]>,
    /// The position in `texts` after the last text of each of
    /// [`LAID_OUT_GROUPS`].
    group_ends: [usize; LAID_OUT_GROUPS.len()],
    /// The positions in `texts` of the texts the viewer shows, all but the
    /// sub-agent metadata, in the order the viewer shows them: by entry,
    /// then by place in the entry.
    viewer_order: Box<[u32]>,
}

/// A text as a layout places it: its text, placement, origin, line breaks
/// ([`SessionSearchTexts::line_breaks`]) and `P`, its place in the order the
/// viewer shows the texts.
type LaidText<'t, P> = (&'t str, Placement, SearchOrigin, &'t [u32], P);

/// A text's place in the order the viewer shows a session's texts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ReadPlace {
    /// A text an append kept, by its index in the viewer's order before the
    /// append. It precedes every text the append wrote: those are of the
    /// entries and messages from the append's first on.
    Kept(u32),
    Read(ReadOrder),
}

impl SessionSearchTexts {
    /// The texts of `cached`'s copy as the cache holds it, whether or not its
    /// transcripts changed since, or of the copy another write replaced it
    /// with. The row of a replaced copy holds the new copy's texts until the
    /// rows next change and name that copy.
    pub(crate) fn read(cached: &CachedSession) -> CopyRead<Self> {
        let copy = cached.clone().waiting();
        let (generation, read) = copy.read_copy(generation_and_texts)?;
        Ok(laid_out(generation, vec![read]))
    }

    /// [`Self::read`] of `cached`, given `held`, the texts of an earlier
    /// read. Returns `held` when the cache holds its copy. When an append
    /// wrote the cached copy over that copy, reads the append's texts and
    /// merges them into `held`; otherwise reads the copy whole.
    pub(crate) fn read_after(cached: &CachedSession, held: &Arc<Self>) -> CopyRead<Arc<Self>> {
        let copy = cached.clone().waiting();
        let read = copy.read_copy(|copy| {
            let generation = copy.generation();
            if generation == held.copy_generation {
                return Ok(CopyTexts::Held);
            }
            Ok(match copy.append_on(held.copy_generation)? {
                Some(append) => CopyTexts::Appended {
                    generation,
                    append,
                    texts: appended_texts(copy, &append)?,
                },
                None => CopyTexts::Whole {
                    generation,
                    texts: texts_in_read_order(copy)?,
                },
            })
        })?;
        Ok(match read {
            CopyTexts::Held => Arc::clone(held),
            CopyTexts::Appended {
                generation,
                append,
                texts,
            } => Arc::new(held.with_append(generation, &append, texts)),
            CopyTexts::Whole { generation, texts } => Arc::new(laid_out(generation, vec![texts])),
        })
    }

    /// The texts of `held`'s messages numbered `ordinals`, in ascending
    /// order, laid out as [`Self::read`] lays out a session's, and each
    /// text's place in the session by its index in the viewer's order.
    /// Leaves out each text of message `ordinal` that `keeps_text(ordinal,
    /// text)` refuses.
    pub(crate) fn read_messages(
        held: &HeldCopy<'_>,
        ordinals: &[usize],
        keeps_text: &dyn Fn(usize, &str) -> bool,
    ) -> Result<(Self, Vec<ReadOrder>)> {
        let mut read = TextsInReadOrder::default();
        held.visit_message_search_texts(ordinals, |text| {
            if text
                .ordinal
                .is_none_or(|ordinal| keeps_text(ordinal, text.text))
            {
                read.push(
                    layout_key(text.field, text.ordinal, text.order),
                    text.origin,
                    text.text,
                );
            }
            ControlFlow::Continue(())
        })?;
        let (texts, group_ends) = in_layout_order(std::slice::from_ref(&read));
        let laid = Self::of_texts(held.generation(), &texts, group_ends);
        let places = laid
            .viewer_order
            .iter()
            .map(|&position| texts[position as usize].4)
            .collect();
        Ok((laid, places))
    }

    /// True when [`Self::read_after`] of the copy `generation` can merge an
    /// append into these texts: their copy is of `generation`'s numbering.
    /// A copy of another numbering, as after a rebuild, is read whole.
    fn can_start_reread_of(&self, generation: i64) -> bool {
        is_one_numbering(self.copy_generation, generation)
    }

    /// Merges `added` into these texts: `append` wrote `added` in the copy
    /// `generation` and kept the rest. Each field group lays out the kept
    /// texts outside every message, the added ones, the kept texts of
    /// messages, then the added ones. Every write rewrites the sub-agent
    /// metadata: `added` alone contains it.
    fn with_append(&self, generation: i64, append: &StoredAppend, added: TextsInReadOrder) -> Self {
        let mut added_in_order = added.texts().collect::<Vec<_>>();
        added_in_order.sort_by_key(|(key, _)| *key);
        let mut added_in_order = added_in_order.into_iter().peekable();
        let mut viewer_index = vec![u32::MAX; self.texts.len()];
        for (index, &position) in self.viewer_order.iter().enumerate() {
            viewer_index[position as usize] =
                u32::try_from(index).expect("a session holds fewer than 4 billion texts");
        }
        let mut texts: Vec<LaidText<ReadPlace>> =
            Vec::with_capacity(self.texts.len() + added.texts.len());
        let mut group_ends = [0; LAID_OUT_GROUPS.len()];
        let mut group_start = 0;
        for (index, group) in LAID_OUT_GROUPS.into_iter().enumerate() {
            let held = group_start..self.group_ends[index];
            group_start = held.end;
            let mut added_to_group = Vec::new();
            while let Some(((_, placement, order), (text, origin, breaks))) =
                added_in_order.next_if(|((added, ..), _)| *added == group)
            {
                added_to_group.push((text, placement, origin, breaks, ReadPlace::Read(order)));
            }
            let added_outside = added_to_group
                .partition_point(|(_, placement, ..)| placement.is_outside_messages());
            let held_outside = held.start
                + self.placements[held.clone()]
                    .partition_point(|placement| placement.is_outside_messages());
            let kept = |positions: Range<usize>| {
                positions
                    .filter(|&position| self.placements[position].is_kept_by(group, append))
                    .map(|position| {
                        (
                            &self.joined[self.texts[position].clone()],
                            self.placements[position],
                            self.origins[position],
                            self.line_breaks_of(position),
                            ReadPlace::Kept(viewer_index[position]),
                        )
                    })
            };
            texts.extend(kept(held.start..held_outside));
            texts.extend(added_to_group.drain(..added_outside));
            texts.extend(kept(held_outside..held.end));
            texts.extend(added_to_group);
            group_ends[index] = texts.len();
        }
        Self::of_texts(generation, &texts, group_ends)
    }

    /// `texts`, in their layout order: the texts of the copy `generation`,
    /// the last text of each of [`LAID_OUT_GROUPS`] before its `group_ends`.
    /// The viewer shows them, all but the sub-agent metadata, by their place.
    fn of_texts<P: Ord + Copy + Send + Sync>(
        generation: i64,
        texts: &[LaidText<P>],
        group_ends: [usize; LAID_OUT_GROUPS.len()],
    ) -> Self {
        let placements = texts.iter().map(|&(_, placement, ..)| placement).collect();
        let origins = texts.iter().map(|&(_, _, origin, ..)| origin).collect();
        let metadata_group = LAID_OUT_GROUPS
            .iter()
            .position(|group| *group == FieldGroup::SubagentMetadata)
            .expect("the sub-agent metadata is laid out");
        let metadata_start = metadata_group
            .checked_sub(1)
            .map_or(0, |before| group_ends[before]);
        let metadata = metadata_start..group_ends[metadata_group];
        let mut viewer_order = (0..texts.len())
            .filter(|position| !metadata.contains(position))
            .map(|position| {
                u32::try_from(position).expect("a session holds fewer than 4 billion texts")
            })
            .collect::<Vec<_>>();
        viewer_order.par_sort_by_key(|&position| texts[position as usize].4);
        let mut line_breaks = Vec::new();
        let mut broken_texts = Vec::new();
        for (position, &(.., breaks, _)) in texts.iter().enumerate() {
            if !breaks.is_empty() {
                broken_texts.push((
                    u32::try_from(position).expect("a session holds fewer than 4 billion texts"),
                    u32::try_from(line_breaks.len())
                        .expect("a session holds fewer than 4 billion line breaks"),
                ));
                line_breaks.extend_from_slice(breaks);
            }
        }
        let texts = texts.iter().map(|&(text, ..)| text).collect::<Vec<_>>();
        let words_need_exact_path = texts
            .iter()
            .map(|text| holds_character_lowercasing_to_ascii(text))
            .collect();
        let (joined, ranges) = joined(&texts);
        Self {
            joined,
            words_need_exact_path,
            dialogue_len: ranges[..group_ends[0]].last().map_or(0, |range| range.end),
            texts: ranges,
            copy_generation: generation,
            placements,
            origins,
            line_breaks: line_breaks.into_boxed_slice(),
            broken_texts: broken_texts.into_boxed_slice(),
            group_ends,
            viewer_order: viewer_order.into_boxed_slice(),
        }
    }

    /// The text at `position` in layout order.
    fn text_at(&self, position: usize) -> &str {
        &self.joined[self.texts[position].clone()]
    }

    /// The text at `position` in layout order, as search counts it, with its
    /// origin.
    pub(super) fn searched_at(&self, position: usize) -> (SearchedText<'_>, SearchOrigin) {
        let text =
            SearchedText::known(self.text_at(position), self.words_need_exact_path[position]);
        (text, self.origins[position])
    }

    /// The function giving the byte range, in the text at `position`, of the
    /// line containing a byte, as the stored text breaks its lines. The space
    /// in place of a line break ends the line before it.
    pub(super) fn line_at(&self, position: usize) -> impl Fn(usize) -> Range<usize> + '_ {
        let text = self.text_at(position);
        let breaks = LineBreaks::Spaces(self.line_breaks_of(position));
        move |byte| breaks.line_around(text, byte)
    }

    /// The text the viewer shows at `index` in its order.
    pub(crate) fn viewer_text(&self, index: usize) -> &str {
        self.text_at(self.viewer_order[index] as usize)
    }

    /// The count of the texts the viewer shows.
    pub(crate) fn viewer_text_count(&self) -> usize {
        self.viewer_order.len()
    }

    /// The number of the message of the text the viewer shows at `index` in
    /// its order; `None` for a text outside every message.
    pub(crate) fn viewer_message(&self, index: usize) -> Option<usize> {
        match self.placements[self.viewer_order[index] as usize] {
            Placement::Message(ordinal) => Some(ordinal),
            Placement::OutsideMessages { .. } => None,
        }
    }

    /// The byte range of the first line of the text the viewer shows at
    /// `index`.
    pub(crate) fn viewer_first_line(&self, index: usize) -> Range<usize> {
        self.line_at(self.viewer_order[index] as usize)(0)
    }

    /// The texts the viewer shows at `indices`, each of `origin`, in the
    /// order of `indices`, each with its index.
    pub(super) fn viewer_texts_at<'t>(
        &'t self,
        indices: &'t [usize],
        origin: SearchOrigin,
    ) -> impl Iterator<Item = (usize, LinedText<'t>)> + 't {
        indices
            .iter()
            .filter(move |&&index| self.origins[self.viewer_order[index] as usize] == origin)
            .map(|&index| (index, self.lined_viewer_text(index)))
    }

    /// The text the viewer shows at `index` in its order, with its origin
    /// and line breaks.
    fn lined_viewer_text(&self, index: usize) -> LinedText<'_> {
        let position = self.viewer_order[index] as usize;
        let (text, origin) = self.searched_at(position);
        LinedText {
            origin,
            text,
            breaks: LineBreaks::Spaces(self.line_breaks_of(position)),
        }
    }

    /// The texts the viewer shows, in its order.
    pub(super) fn viewer_texts(&self) -> impl Iterator<Item = LinedText<'_>> + '_ {
        (0..self.viewer_order.len()).map(|index| self.lined_viewer_text(index))
    }

    /// The texts of `origin` the viewer shows, in its order, each with its
    /// index there. When `messages` is given, only the texts of those
    /// messages.
    pub(super) fn viewer_texts_of<'t>(
        &'t self,
        origin: SearchOrigin,
        messages: Option<&'t [MessageRange]>,
    ) -> impl Iterator<Item = (usize, LinedText<'t>)> + 't {
        self.viewer_order
            .iter()
            .enumerate()
            .filter(move |&(_, &position)| self.origins[position as usize] == origin)
            .filter(move |&(index, _)| {
                messages.is_none_or(|messages| {
                    self.viewer_message(index).is_some_and(|ordinal| {
                        messages
                            .iter()
                            .any(|range| range.contains(&MessageRange::single(ordinal)))
                    })
                })
            })
            .map(|(index, _)| (index, self.lined_viewer_text(index)))
    }

    /// The line breaks of the text at `position`: empty for a text without
    /// one.
    fn line_breaks_of(&self, position: usize) -> &[u32] {
        let found = self
            .broken_texts
            .binary_search_by_key(&position, |&(broken, _)| broken as usize);
        let Ok(index) = found else {
            return &[];
        };
        let start = self.broken_texts[index].1 as usize;
        let end = self
            .broken_texts
            .get(index + 1)
            .map_or(self.line_breaks.len(), |&(_, next)| next as usize);
        &self.line_breaks[start..end]
    }

    /// The byte length of each text, in layout order.
    pub(super) fn text_lengths(&self) -> impl ExactSizeIterator<Item = usize> + '_ {
        self.texts.iter().map(|range| range.len())
    }

    /// The byte length of the text at `position` in layout order.
    pub(super) fn text_length(&self, position: usize) -> usize {
        self.texts[position].len()
    }

    /// The positions in layout order of the texts of the messages `messages`
    /// numbers, in runs. Leaves out the texts outside every message.
    pub(super) fn positions_of_messages(&self, messages: &[MessageRange]) -> Vec<Range<usize>> {
        let mut positions = Vec::new();
        let mut group_start = 0;
        for &group_end in &self.group_ends {
            let group = &self.placements[group_start..group_end];
            for range in messages {
                let start =
                    group.partition_point(|&placement| placement < Placement::Message(range.start));
                let end =
                    group.partition_point(|&placement| placement <= Placement::Message(range.end));
                if start < end {
                    positions.push(group_start + start..group_start + end);
                }
            }
            group_start = group_end;
        }
        positions
    }

    /// Each text with its origin, in order, but the sub-agent metadata's.
    /// Test-only: a test compares the viewer's search texts with the list's
    /// without the sub-agent metadata the viewer doesn't show, and only this
    /// layout records which texts those are.
    #[cfg(test)]
    pub(crate) fn texts_outside_subagent_metadata(&self) -> Vec<(&str, SearchOrigin)> {
        let metadata = self.group_positions(FieldGroup::SubagentMetadata);
        self.texts
            .iter()
            .zip(&self.origins)
            .enumerate()
            .filter(|(index, _)| !metadata.contains(index))
            .map(|(_, (range, origin))| (&self.joined[range.clone()], *origin))
            .collect()
    }

    /// The positions in `texts` of `group`'s texts.
    #[cfg(test)]
    fn group_positions(&self, group: FieldGroup) -> std::ops::Range<usize> {
        let index = LAID_OUT_GROUPS
            .iter()
            .position(|laid_out| *laid_out == group)
            .expect("the group is laid out");
        let start = index
            .checked_sub(1)
            .map_or(0, |before| self.group_ends[before]);
        start..self.group_ends[index]
    }

    /// Every text, each after a separator.
    pub fn joined(&self) -> &Arc<str> {
        &self.joined
    }

    /// The dialogue's texts, each after a separator: the start of
    /// [`Self::joined`].
    pub fn dialogue(&self) -> &str {
        &self.joined[..self.dialogue_len]
    }
}

/// A text's field group, in the order a parsed row joins its texts:
/// `full_text`, then `agent_search_text` (sub-agents' text, ending with the
/// sub-agent metadata), then `thinking_and_tool_call_text`. A row read from
/// the cache then shows the context line a parsed row shows.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FieldGroup {
    Dialogue,
    SubagentText,
    SubagentMetadata,
    ThinkingAndToolCalls,
    /// Semantic turns are not search texts; a read of search texts doesn't
    /// return any.
    SemanticTurns,
}

/// The field groups of search texts, in layout order.
const LAID_OUT_GROUPS: [FieldGroup; 4] = [
    FieldGroup::Dialogue,
    FieldGroup::SubagentText,
    FieldGroup::SubagentMetadata,
    FieldGroup::ThinkingAndToolCalls,
];

impl FieldGroup {
    fn of(field: SearchField) -> Self {
        match field {
            SearchField::Full => Self::Dialogue,
            SearchField::Agent => Self::SubagentText,
            SearchField::Supplement => Self::SubagentMetadata,
            SearchField::Thinking => Self::ThinkingAndToolCalls,
            SearchField::Semantic => Self::SemanticTurns,
        }
    }
}

/// A text's place among its field group's texts: the texts outside every
/// message by their entry's sequence, then each message's texts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Placement {
    OutsideMessages { entry: i64 },
    Message(usize),
}

impl Placement {
    fn of(ordinal: Option<usize>, order: ReadOrder) -> Self {
        match ordinal {
            None => Self::OutsideMessages {
                entry: order.entry_sequence(),
            },
            Some(ordinal) => Self::Message(ordinal),
        }
    }

    fn is_outside_messages(self) -> bool {
        matches!(self, Self::OutsideMessages { .. })
    }

    /// True when `append` kept the text of `group` at this placement. Every
    /// write rewrites the sub-agent metadata.
    fn is_kept_by(self, group: FieldGroup, append: &StoredAppend) -> bool {
        if group == FieldGroup::SubagentMetadata {
            return false;
        }
        match (self, append.first_message) {
            (Self::OutsideMessages { entry }, _) => entry < append.first_entry,
            (Self::Message(_), None) => true,
            (Self::Message(ordinal), Some(first)) => {
                i64::try_from(ordinal).is_ok_and(|ordinal| ordinal < first)
            }
        }
    }
}

/// A text's place in the session's layout: its field group, its placement,
/// then its place in the order a read of the session alone returns it.
type LayoutKey = (FieldGroup, Placement, ReadOrder);

/// The layout key of a text of `field` in the message `ordinal`, at `order`
/// in its session.
fn layout_key(field: SearchField, ordinal: Option<usize>, order: ReadOrder) -> LayoutKey {
    (FieldGroup::of(field), Placement::of(ordinal, order), order)
}

/// A copy's texts as a read after an earlier read finds them.
enum CopyTexts {
    /// The held texts are the copy's.
    Held,
    /// An append wrote the copy of `generation` over the held texts' copy;
    /// `texts` are the append's.
    Appended {
        generation: i64,
        append: StoredAppend,
        texts: TextsInReadOrder,
    },
    /// Every text of the copy of `generation`.
    Whole {
        generation: i64,
        texts: TextsInReadOrder,
    },
}

/// The search texts of `held`, in the order its read returns them.
fn texts_in_read_order(held: &HeldCopy<'_>) -> Result<TextsInReadOrder> {
    let mut read = TextsInReadOrder::default();
    held.visit_search_texts(&TimeFilter::default(), |text| {
        read.push(
            layout_key(text.field, text.ordinal, text.order),
            text.origin,
            text.text,
        );
        ControlFlow::Continue(())
    })?;
    Ok(read)
}

/// [`texts_in_read_order`], with the generation of `held`'s copy.
fn generation_and_texts(held: &HeldCopy<'_>) -> Result<(i64, TextsInReadOrder)> {
    Ok((held.generation(), texts_in_read_order(held)?))
}

/// Reads `append`'s search texts in `held`'s copy, in the order its read
/// returns them.
fn appended_texts(held: &HeldCopy<'_>, append: &StoredAppend) -> Result<TextsInReadOrder> {
    let mut read = TextsInReadOrder::default();
    held.visit_appended_search_texts(append, |text| {
        read.push(
            layout_key(text.field, text.ordinal, text.order),
            text.origin,
            text.text,
        );
        ControlFlow::Continue(())
    })?;
    Ok(read)
}

/// Texts of one session, one after another, each with its layout key,
/// origin and line breaks.
#[derive(Default)]
struct TextsInReadOrder {
    text: String,
    texts: Vec<ReadText>,
    /// Each text's line breaks, as [`SessionSearchTexts::line_breaks`]
    /// holds them.
    line_breaks: Vec<u32>,
}

/// One of [`TextsInReadOrder`]'s texts.
struct ReadText {
    key: LayoutKey,
    origin: SearchOrigin,
    /// The text's bytes in [`TextsInReadOrder::text`].
    bytes: Range<usize>,
    /// The text's line breaks in [`TextsInReadOrder::line_breaks`].
    breaks: Range<usize>,
}

impl TextsInReadOrder {
    /// Adds `text` with its whitespace normalised, as the parse lays out a
    /// row's texts, noting its line breaks. Drops a text of whitespace
    /// alone, as the parse does.
    fn push(&mut self, key: LayoutKey, origin: SearchOrigin, text: &str) {
        let start = self.text.len();
        let breaks_start = self.line_breaks.len();
        push_whitespace_normalized_with_line_breaks(&mut self.text, text, &mut self.line_breaks);
        if self.text.len() > start {
            self.texts.push(ReadText {
                key,
                origin,
                bytes: start..self.text.len(),
                breaks: breaks_start..self.line_breaks.len(),
            });
        }
    }

    /// Each text with its layout key.
    fn texts(&self) -> impl Iterator<Item = (LayoutKey, (&str, SearchOrigin, &[u32]))> {
        (0..self.texts.len()).map(|index| (self.texts[index].key, self.text_at(index)))
    }

    /// The text pushed at `index`, with its origin and line breaks.
    fn text_at(&self, index: usize) -> (&str, SearchOrigin, &[u32]) {
        let read = &self.texts[index];
        (
            &self.text[read.bytes.clone()],
            read.origin,
            &self.line_breaks[read.breaks.clone()],
        )
    }
}

/// The texts of `pieces`, all of one session's copy of `generation`, in
/// layout order. Texts of equal keys keep their order in `pieces`. Sorts and
/// copies across threads.
fn laid_out(generation: i64, pieces: Vec<TextsInReadOrder>) -> SessionSearchTexts {
    let (texts, group_ends) = in_layout_order(&pieces);
    SessionSearchTexts::of_texts(generation, &texts, group_ends)
}

/// The texts of `pieces` in layout order, each with its place in the
/// session, and the end of each of [`LAID_OUT_GROUPS`]. Texts of equal keys
/// keep their order in `pieces`.
fn in_layout_order(
    pieces: &[TextsInReadOrder],
) -> (Vec<LaidText<'_, ReadOrder>>, [usize; LAID_OUT_GROUPS.len()]) {
    // Sort each text's key with its piece and its place in the piece: the
    // sort then moves these, without the text's range, origin and line
    // breaks.
    let mut ordered = pieces
        .iter()
        .enumerate()
        .flat_map(|(piece, texts)| {
            let keys = texts.texts.iter().enumerate();
            keys.map(move |(text, read)| (read.key, piece, text))
        })
        .collect::<Vec<_>>();
    ordered.par_sort_by_key(|(key, ..)| *key);
    let group_ends = LAID_OUT_GROUPS
        .map(|group| ordered.partition_point(|((text_group, ..), ..)| *text_group <= group));
    let texts = ordered
        .iter()
        .map(|&((_, placement, order), piece, text)| {
            let (text, origin, breaks) = pieces[piece].text_at(text);
            (text, placement, origin, breaks, order)
        })
        .collect::<Vec<_>>();
    (texts, group_ends)
}

/// `texts`, in their order, each after a separator once the joined text
/// contains a byte, and each text's range in the joined text.
fn joined(texts: &[&str]) -> (Arc<str>, Box<[Range<usize>]>) {
    let mut end = 0;
    let ranges = texts
        .iter()
        .map(|text| {
            let start = if end == 0 {
                0
            } else {
                end + PADDED_MESSAGE_SEPARATOR.len()
            };
            end = start + text.len();
            start..end
        })
        .collect::<Box<[_]>>();
    (joined_once(texts, &ranges), ranges)
}

/// Bytes of texts a thread copies at once.
const BYTES_PER_COPY_TASK: usize = 1 << 20;

/// `texts` copied once, across threads, each to its range in `ranges`, with
/// the separator filling each gap between two ranges. The first range starts
/// at 0, and each gap is empty or as long as the separator.
fn joined_once(texts: &[&str], ranges: &[Range<usize>]) -> Arc<str> {
    let length = ranges.last().map_or(0, |range| range.end);
    let mut joined = Arc::<[u8]>::new_uninit_slice(length);
    let mut unfilled = Arc::get_mut(&mut joined).expect("a new allocation has one owner");
    // Each task: its bytes, the offset of its first byte in the joined text,
    // and the positions of the texts it copies.
    let mut tasks = Vec::new();
    let mut task_start = 0;
    let mut copied = 0;
    for (index, range) in ranges.iter().enumerate() {
        if range.end - copied >= BYTES_PER_COPY_TASK || index + 1 == ranges.len() {
            let (bytes, rest) = unfilled.split_at_mut(range.end - copied);
            tasks.push((bytes, copied, task_start..index + 1));
            unfilled = rest;
            task_start = index + 1;
            copied = range.end;
        }
    }
    tasks
        .into_par_iter()
        .for_each(|(bytes, offset, positions)| {
            let mut filled = 0;
            for position in positions {
                let range = &ranges[position];
                let text_start = range.start - offset;
                bytes[filled..text_start].write_copy_of_slice(
                    &PADDED_MESSAGE_SEPARATOR.as_bytes()[..text_start - filled],
                );
                bytes[text_start..range.end - offset]
                    .write_copy_of_slice(texts[position].as_bytes());
                filled = range.end - offset;
            }
        });
    // SAFETY: the tasks' slices cover every byte, and each task writes every
    // byte of its slice: each text's range, and the gap before it.
    let joined = unsafe { joined.assume_init() };
    // SAFETY: the bytes are texts and separators, each valid UTF-8, joined
    // whole; `str` and `[u8]` share their layout.
    unsafe { Arc::from_raw(Arc::into_raw(joined) as *const str) }
}

/// Reads the texts of each of `copies` as the cache holds it, and hands them
/// to `reply` with the copy's key as its read ends. Reads each session on
/// its own, through the cache's indexes on the session. With texts in
/// `held`, reads only an append's texts on them.
fn read_copies(
    copies: &[CachedSession],
    held: &HashMap<SessionKey, Arc<SessionSearchTexts>>,
    reply: BatchReply<'_>,
) {
    copies.par_iter().for_each(|cached| {
        let key = cached.copy_key();
        let read = read_texts(cached, held.get(&key.session));
        reply(vec![(key, read)]);
    });
}

/// [`SessionSearchTexts::read`] of `cached`, or
/// [`SessionSearchTexts::read_after`] the texts `held`, or the cause of its
/// miss.
fn read_texts(cached: &CachedSession, held: Option<&Arc<SessionSearchTexts>>) -> TextsReadResult {
    let read = match held {
        Some(held) => SessionSearchTexts::read_after(cached, held),
        None => SessionSearchTexts::read(cached).map(Arc::new),
    };
    read.map_err(ReadFailure::of_miss)
}

/// The most waves the first read of every row's texts is scanned in. The
/// search bar's count of sessions loading decreases as each wave ends.
const FIRST_READ_WAVES: usize = 16;

/// [`read_copies`] for the copies of every row of the list, in one scan of
/// each table holding search text, in waves of row ranges. `reply` receives
/// each copy after the wave that reads its last row, laid out while the next
/// wave scans. A scan reads the whole cache whatever the copies, and reading
/// every row one session at a time takes longer.
fn read_every_row_copy(copies: &[CachedSession], reply: BatchReply<'_>) {
    let references = copies.iter().collect::<Vec<_>>();
    let mut pieces = copies.iter().map(|_| Vec::new()).collect::<Vec<_>>();
    let mut is_replied = vec![false; copies.len()];
    let scanned = rayon::scope(|layouts| {
        scan_search_texts_in_waves(
            &references,
            FIRST_READ_WAVES,
            TextCollector::default,
            |_, held| generation_and_texts(held),
            |wave| {
                for collector in wave.reads {
                    for (copy, texts) in collector.by_copy {
                        pieces[copy].push(texts);
                    }
                }
                let done = wave
                    .copies
                    .into_iter()
                    .map(|(copy, scanned)| {
                        is_replied[copy] = true;
                        (copy, scanned, std::mem::take(&mut pieces[copy]))
                    })
                    .collect::<Vec<_>>();
                if !done.is_empty() {
                    layouts.spawn(move |_| reply(laid_out_copies(copies, done)));
                }
            },
        )
    });
    if let Err(error) = scanned {
        let failure = ReadFailure::of(&error);
        reply(
            copies
                .iter()
                .zip(is_replied)
                .filter(|(_, is_replied)| !is_replied)
                .map(|(cached, _)| (cached.copy_key(), Err(failure.clone())))
                .collect(),
        );
    }
}

/// The texts of each of `done`, copies of `copies` by position, laid out
/// from what the scan found of it.
fn laid_out_copies(
    copies: &[CachedSession],
    done: Vec<(usize, ScannedCopyTexts, Vec<TextsInReadOrder>)>,
) -> Vec<TextsRead> {
    done.into_par_iter()
        .map(|(copy, scanned, pieces)| {
            let cached = &copies[copy];
            let texts = match scanned {
                Ok(ScannedCopy::Scanned(())) => Ok(Arc::new(laid_out(cached.generation(), pieces))),
                Ok(ScannedCopy::ReadAlone((generation, read))) => {
                    Ok(Arc::new(laid_out(generation, vec![read])))
                }
                Err(miss) => Err(ReadFailure::of_miss(miss)),
            };
            (cached.copy_key(), texts)
        })
        .collect()
}

/// A scan's result for one copy: its texts in the scan's pieces, its texts
/// read alone with their copy's generation, or the cause of its miss.
type ScannedCopyTexts = CopyRead<ScannedCopy<(), (i64, TextsInReadOrder)>>;

/// Receives the reads of each batch of copies as the batch's read ends.
pub(crate) type BatchReply<'a> = &'a (dyn Fn(Vec<TextsRead>) + Sync);

/// A read of a copy's search texts.
pub(crate) type TextsRead = (CopyKey, TextsReadResult);

/// The texts a read of a copy found, or the cause of its failure.
pub(crate) type TextsReadResult = std::result::Result<Arc<SessionSearchTexts>, ReadFailure>;

/// The reason a read of a copy's search texts didn't return any, as the TUI
/// names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    /// The session is no longer in the session cache.
    NoLongerCached,
    /// The session's cached copy is not ready yet: the search bar counts it
    /// as loading.
    NotReady,
    Error(Arc<str>),
}

impl ReadFailure {
    pub(crate) fn of(error: &crate::error::AppError) -> Self {
        Self::Error(error.to_string().into())
    }

    /// The TUI's name for `miss`.
    pub(crate) fn of_miss(miss: CopyMiss) -> Self {
        match miss {
            CopyMiss::NotThere => Self::NoLongerCached,
            CopyMiss::NotReady => Self::NotReady,
            CopyMiss::ReadError(error) => Self::of(&error),
        }
    }

    /// True when the session counts as loading, not unreadable.
    pub(crate) fn is_loading(&self) -> bool {
        matches!(self, Self::NotReady)
    }
}

impl std::fmt::Display for ReadFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoLongerCached => formatter.write_str("no longer in the session cache"),
            Self::NotReady => formatter.write_str("its cached copy is not ready yet"),
            Self::Error(error) => formatter.write_str(error),
        }
    }
}

/// The copies of the list's rows whose texts are to be read, and how.
pub(crate) enum CopiesToRead {
    /// Every row's copy, when no session has held texts for an appended
    /// reread: at launch and after a cache rebuild. One scan of the cache
    /// reads them, in waves.
    EveryRow(Vec<CachedSession>),
    /// The changed rows' copies, each session read on its own.
    EachSession {
        copies: Vec<CachedSession>,
        /// The texts of earlier copies of the sessions, by session: an
        /// appended reread merges an append's texts into them.
        held: HashMap<SessionKey, Arc<SessionSearchTexts>>,
    },
}

impl CopiesToRead {
    pub(crate) fn copies(&self) -> &[CachedSession] {
        match self {
            Self::EveryRow(copies) | Self::EachSession { copies, .. } => copies,
        }
    }

    /// The texts of each copy, handed to `reply` a batch at a time as each
    /// batch's read ends.
    pub(crate) fn read_in_batches(&self, reply: BatchReply<'_>) {
        match self {
            Self::EveryRow(copies) => read_every_row_copy(copies, reply),
            Self::EachSession { copies, held } => read_copies(copies, held, reply),
        }
    }

    /// The texts of each copy, in the copies' order, once every batch's read
    /// ends.
    pub(crate) fn read(&self) -> Vec<TextsRead> {
        let reads = std::sync::Mutex::new(HashMap::with_capacity(self.copies().len()));
        self.read_in_batches(&|batch| {
            reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(batch);
        });
        let mut reads = reads
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.copies()
            .iter()
            .map(|cached| {
                let key = cached.copy_key();
                let read = reads
                    .remove(&key)
                    .expect("the read of every copy replies with the copy");
                (key, read)
            })
            .collect()
    }

    /// A read of each copy that failed with `failure`.
    pub(crate) fn failed(&self, failure: &ReadFailure) -> Vec<TextsRead> {
        self.copies()
            .iter()
            .map(|cached| (cached.copy_key(), Err(failure.clone())))
            .collect()
    }
}

/// One row range's texts, by the position of their session in the scanned
/// copies.
#[derive(Default)]
struct TextCollector {
    by_copy: HashMap<usize, TextsInReadOrder>,
}

impl TextVisitor for TextCollector {
    fn examine(&mut self, _text: &str) -> bool {
        true
    }

    fn keep(&mut self, row: &ScannedRow, text: &str) {
        self.by_copy.entry(row.copy).or_default().push(
            layout_key(row.field, row.ordinal, row.order),
            row.origin,
            text,
        );
    }
}

/// The search texts read into memory, by session: for each session a row
/// lists, the texts of the newest copy read, and the read of the copy the
/// row reads.
#[derive(Default)]
pub struct SearchTextsInMemory {
    by_session: HashMap<SessionKey, HeldSession>,
}

/// One session's texts in memory.
struct HeldSession {
    /// The generation of the copy the session's row reads.
    generation: i64,
    read: CopyReadState,
    /// The texts search reads: the row's copy's once read, until then those
    /// of the newest earlier copy read.
    texts: Option<HeldTexts>,
}

/// The texts read for one copy of a session.
struct HeldTexts {
    /// The generation of the copy the read was asked for. The texts can be
    /// of a later copy ([`SessionSearchTexts::copy_generation`]).
    requested_generation: i64,
    texts: Arc<SessionSearchTexts>,
}

/// The read of the copy a session's row reads.
#[derive(Clone, PartialEq, Eq)]
enum CopyReadState {
    Held,
    Reading,
    /// The read didn't return the copy's texts. While none of the session's
    /// earlier texts are held, the search bar counts a copy that is not
    /// ready as loading, and any other as unreadable. The copy is read again
    /// when the rows next change.
    Missed(ReadFailure),
}

/// The sessions without texts in memory, by cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionsWithoutTexts {
    /// Sessions whose first read is running, or whose cached copy is not
    /// ready yet.
    pub loading: usize,
    /// Sessions whose read failed, or that are no longer in the session
    /// cache.
    pub unreadable: usize,
}

impl SessionsWithoutTexts {
    /// Counts a session whose read missed with `failure`.
    pub(crate) fn count(&mut self, failure: &ReadFailure) {
        if failure.is_loading() {
            self.loading += 1;
        } else {
            self.unreadable += 1;
        }
    }
}

impl SearchTextsInMemory {
    /// The texts of each of `conversations` the session cache holds. A
    /// session whose read fails, or whose copy is no longer in the session
    /// cache, doesn't get any.
    pub fn read<C: Borrow<Conversation> + Sync>(conversations: &[C]) -> Self {
        let copies = conversations
            .iter()
            .filter_map(|conversation| conversation.borrow().cached_session.clone())
            .collect::<Vec<_>>();
        let mut in_memory = Self::default();
        for (copy, read) in CopiesToRead::EveryRow(copies).read() {
            let (read, texts) = match read {
                Ok(texts) => (
                    CopyReadState::Held,
                    Some(HeldTexts {
                        requested_generation: copy.generation,
                        texts,
                    }),
                ),
                Err(failure) => (CopyReadState::Missed(failure), None),
            };
            in_memory.by_session.insert(
                copy.session,
                HeldSession {
                    generation: copy.generation,
                    read,
                    texts,
                },
            );
        }
        in_memory
    }

    /// The texts search reads for `conversation`'s session: its copy's, or
    /// until they are read, those of the newest earlier copy read.
    pub fn get(&self, conversation: &Conversation) -> Option<&SessionSearchTexts> {
        self.shared(conversation).map(|texts| &**texts)
    }

    /// [`Self::get`], shared.
    pub fn shared(&self, conversation: &Conversation) -> Option<&Arc<SessionSearchTexts>> {
        let held = self.held_session(conversation)?;
        held.texts.as_ref().map(|held| &held.texts)
    }

    /// The reason the read of `conversation`'s copy didn't return its texts;
    /// `None` unless that read missed.
    pub fn read_failure(&self, conversation: &Conversation) -> Option<&ReadFailure> {
        match &self.held_session(conversation)?.read {
            CopyReadState::Missed(failure) => Some(failure),
            CopyReadState::Held | CopyReadState::Reading => None,
        }
    }

    fn held_session(&self, conversation: &Conversation) -> Option<&HeldSession> {
        let cached = conversation.cached_session.as_ref()?;
        self.by_session.get(&cached.copy_key().session)
    }

    /// The sessions without texts in memory: being read for the first time
    /// or not ready yet, or whose read failed.
    pub fn sessions_without_texts(&self) -> SessionsWithoutTexts {
        let mut without = SessionsWithoutTexts::default();
        for session in self.by_session.values().filter(|held| held.texts.is_none()) {
            match &session.read {
                CopyReadState::Reading => without.loading += 1,
                CopyReadState::Missed(failure) => without.count(failure),
                CopyReadState::Held => {}
            }
        }
        without
    }

    /// The count of sessions being read again; search uses their held texts
    /// until each read ends.
    pub fn sessions_updating(&self) -> usize {
        self.by_session
            .values()
            .filter(|held| held.texts.is_some() && held.read == CopyReadState::Reading)
            .count()
    }

    /// Keeps the texts of the sessions `conversations` list and drops the
    /// rest. Marks each copy new to its row, or with a missed read, as being
    /// read, and returns those copies. An appended reread starts from a
    /// session's held texts only when their copy is of the row's numbering
    /// of generations ([`SessionSearchTexts::can_start_reread_of`]). After a
    /// rebuild, every changed row reads its copy whole, and when every row
    /// changed, in one scan.
    pub(crate) fn keep_copies_of<C: Borrow<Conversation>>(
        &mut self,
        conversations: &[C],
    ) -> CopiesToRead {
        let mut kept = HashMap::with_capacity(conversations.len());
        let mut copies = Vec::new();
        let mut held_texts = HashMap::new();
        for conversation in conversations {
            let Some(cached) = &conversation.borrow().cached_session else {
                continue;
            };
            let CopyKey {
                session,
                generation,
            } = cached.copy_key();
            let held = match self.by_session.remove(&session) {
                Some(held)
                    if held.generation == generation
                        && !matches!(held.read, CopyReadState::Missed(_)) =>
                {
                    held
                }
                held => {
                    copies.push(cached.clone());
                    let texts = held.and_then(|held| held.texts);
                    if let Some(texts) = texts
                        .as_ref()
                        .filter(|texts| texts.texts.can_start_reread_of(generation))
                    {
                        held_texts.insert(session.clone(), Arc::clone(&texts.texts));
                    }
                    HeldSession {
                        generation,
                        read: CopyReadState::Reading,
                        texts,
                    }
                }
            };
            kept.insert(session, held);
        }
        let are_every_row = copies.len() == kept.len() && held_texts.is_empty();
        self.by_session = kept;
        if are_every_row {
            CopiesToRead::EveryRow(copies)
        } else {
            CopiesToRead::EachSession {
                copies,
                held: held_texts,
            }
        }
    }

    /// Holds the texts of `read`, a read of `copy`. A read of the row's copy
    /// always replaces the session's texts and ends the session's read, also
    /// after a rebuild numbered the copy below the texts held. A read of an
    /// earlier copy replaces only older texts, and the session stays being
    /// read. A failed read keeps the texts held before it.
    pub(crate) fn finish_read(&mut self, copy: CopyKey, read: TextsReadResult) {
        let Some(held) = self.by_session.get_mut(&copy.session) else {
            return;
        };
        let is_row_copy = copy.generation == held.generation;
        if is_row_copy && held.read != CopyReadState::Reading {
            return;
        }
        match read {
            Ok(texts) if is_row_copy => {
                held.texts = Some(HeldTexts {
                    requested_generation: copy.generation,
                    texts,
                });
                held.read = CopyReadState::Held;
            }
            Ok(texts) => {
                if held
                    .texts
                    .as_ref()
                    .is_none_or(|held| held.requested_generation <= copy.generation)
                {
                    held.texts = Some(HeldTexts {
                        requested_generation: copy.generation,
                        texts,
                    });
                }
            }
            Err(failure) if is_row_copy => held.read = CopyReadState::Missed(failure),
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `texts` pushed one by one onto a string, each after a separator once
    /// the string holds a byte.
    fn pushed_one_by_one(texts: &[&str]) -> String {
        let mut joined = String::new();
        for text in texts {
            if !joined.is_empty() {
                joined.push_str(PADDED_MESSAGE_SEPARATOR);
            }
            joined.push_str(text);
        }
        joined
    }

    /// `texts`, the first `dialogue_texts` of them the dialogue, the rest
    /// sub-agents' text, each its own message's.
    fn session_of(texts: &[&str], dialogue_texts: usize) -> SessionSearchTexts {
        let placed = texts
            .iter()
            .enumerate()
            .map(|(ordinal, text)| {
                (
                    *text,
                    Placement::Message(ordinal),
                    SearchOrigin::Said,
                    &[][..],
                    ReadPlace::Kept(ordinal as u32),
                )
            })
            .collect::<Vec<_>>();
        let mut group_ends = [texts.len(); LAID_OUT_GROUPS.len()];
        group_ends[0] = dialogue_texts;
        SessionSearchTexts::of_texts(1, &placed, group_ends)
    }

    #[test]
    fn joined_texts_equal_texts_pushed_one_by_one_across_copy_tasks() {
        let long = "é".repeat(BYTES_PER_COPY_TASK / 3);
        let longer = "x".repeat(BYTES_PER_COPY_TASK + 1);
        for texts in [
            vec![],
            vec![""],
            vec!["", "", "first", "", "second"],
            vec![
                long.as_str(),
                "",
                "short",
                longer.as_str(),
                "",
                long.as_str(),
            ],
            vec![longer.as_str(), longer.as_str()],
        ] {
            let joined = session_of(&texts, texts.len());
            assert_eq!(
                &*joined.joined,
                pushed_one_by_one(&texts),
                "the texts join as pushed one by one: {} texts",
                texts.len()
            );
            assert_eq!(
                (0..texts.len())
                    .map(|position| joined.text_at(position))
                    .collect::<Vec<_>>(),
                texts,
                "each text's range holds the text"
            );
        }
    }

    #[test]
    fn dialogue_is_its_texts_joined_without_the_other_fields_texts() {
        let texts = ["asked", "", "answered", "tool call", "thinking"];
        for dialogue_texts in 0..=texts.len() {
            assert_eq!(
                session_of(&texts, dialogue_texts).dialogue(),
                pushed_one_by_one(&texts[..dialogue_texts]),
                "the dialogue is the first {dialogue_texts} texts, joined"
            );
        }
    }
}
