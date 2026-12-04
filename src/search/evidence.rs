use crate::agent::refs::MessageRange;
use crate::history::Conversation;
use crate::history::message_texts::PADDED_MESSAGE_SEPARATOR;
use crate::search::byte_search::{AsciiCaselessFinder, NonAsciiCapitals};
use crate::search::lexical::{SearchTextsInMemory, SearchableConversation, SessionSearchTexts};
use crate::search::literal::Literal;
use crate::search::query::ParsedQuery;
use crate::search::separated_texts::SeparatedTexts;
use crate::text_match::{is_word_start, normalize_for_search};
use rayon::prelude::*;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::iter;
use std::ops::Range;
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LexicalEvidence {
    /// The row's title and summary as the evidence read them: a refresh can
    /// retitle the row before the evidence is built again.
    title_and_summary: Vec<String>,
    /// The session's texts after the title and summary; `None` for the
    /// conversation's whole texts: its `full_text`, then its
    /// `agent_search_text` and `thinking_and_tool_call_text`.
    body: Option<EvidenceBody>,
    /// Ranges in `title_and_summary`, then `body`, each after a separator.
    pub context_ranges: Vec<(usize, usize)>,
    /// Under a window, the hits the evidence found of each of the query's
    /// literals, as ranges like `context_ranges`. `None` without a window,
    /// and for a cached row without texts in memory.
    window_literal_hits: Option<Vec<LiteralHits>>,
}

/// One of the query's literals and the ranges of its hits in the texts of
/// a [`LexicalEvidence`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiteralHits {
    pub(crate) text: String,
    pub(crate) ranges: Vec<(usize, usize)>,
}

/// The texts evidence reads after a row's title and summary, as ranges of
/// one text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EvidenceBody {
    /// The texts held in memory, or under a window the texts of the messages
    /// inside it of a row not in the session cache.
    text: Arc<str>,
    /// The ranges of `text` read, each after a separator but the first.
    text_ranges: Box<[Range<usize>]>,
    /// Under a window, the range of `text` the row shows in place of the
    /// conversation's preview: empty without a text of the dialogue or of a
    /// sub-agent inside the window. `None` without a window.
    window_preview: Option<Range<usize>>,
}

impl LexicalEvidence {
    /// The texts `context_ranges` index, `conversation` being the row the
    /// evidence was built for.
    pub(crate) fn texts<'a>(&'a self, conversation: &'a Conversation) -> SeparatedTexts<'a> {
        match &self.body {
            Some(body) => self.body_texts(body),
            None => SeparatedTexts::new(self.title_and_summary().chain([
                conversation.full_text.as_str(),
                conversation.agent_search_text.as_str(),
                conversation.thinking_and_tool_call_text.as_str(),
            ])),
        }
    }

    /// Under a window, the texts the evidence read, the row's title and
    /// summary then the texts of its messages inside the window, with the
    /// hits it found in them of each of the query's literals. `None` without
    /// a window, and for a cached row without texts in memory.
    pub(crate) fn literal_hits_under_window(&self) -> Option<(SeparatedTexts<'_>, &[LiteralHits])> {
        let body = self.body.as_ref()?;
        let hits = self.window_literal_hits.as_deref()?;
        Some((self.body_texts(body), hits))
    }

    /// The row's title and summary, then the texts of `body`.
    fn body_texts<'a>(&'a self, body: &'a EvidenceBody) -> SeparatedTexts<'a> {
        SeparatedTexts::new(
            self.title_and_summary().chain(
                body.text_ranges
                    .iter()
                    .map(|range| &body.text[range.clone()]),
            ),
        )
    }

    /// The line the row shows without a context line: under a window, the
    /// first text of the dialogue of the messages inside it, else of a
    /// sub-agent's; without a window, `conversation`'s preview.
    pub(crate) fn preview<'a>(&'a self, conversation: &'a Conversation) -> &'a str {
        match &self.body {
            Some(EvidenceBody {
                text,
                window_preview: Some(preview),
                ..
            }) => &text[preview.clone()],
            _ => &conversation.preview,
        }
    }

    fn title_and_summary(&self) -> impl Iterator<Item = &str> {
        self.title_and_summary.iter().map(String::as_str)
    }
}

#[derive(Clone, Copy, Debug)]
struct TermHit {
    start: usize,
    end: usize,
    term_idx: usize,
}

/// A set of a context line's specs, such as those with a hit: spec `i` is
/// bit `i`.
pub(crate) type SpecMask = u64;

/// The most specs a context line reads: a [`SpecMask`] holds a bit for each.
pub(crate) const MAX_CONTEXT_SPECS: usize = SpecMask::BITS as usize;

#[derive(Clone, Debug)]
struct HitCluster {
    start: usize,
    end: usize,
    unique_terms: SpecMask,
    missing_terms: SpecMask,
    adjacent_pairs: u32,
    last_hit_end: usize,
    last_term_idx: usize,
}

impl HitCluster {
    fn span(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    fn unique_count(&self) -> u32 {
        self.unique_terms.count_ones()
    }

    fn missing_count(&self) -> u32 {
        self.missing_terms.count_ones()
    }
}

#[derive(Clone)]
enum EvidenceSpec {
    Normalized(String),
    Literal(Literal),
}

impl EvidenceSpec {
    fn key(&self) -> (&str, bool) {
        match self {
            Self::Normalized(term) => (term.as_str(), false),
            Self::Literal(literal) => (literal.text(), true),
        }
    }

    fn has_match(&self, text: &str) -> bool {
        match self {
            Self::Normalized(term) => find_first_normalized_match(text, term).is_some(),
            Self::Literal(literal) => literal.matches(text),
        }
    }

    fn ranges(&self, text: &str) -> Vec<(usize, usize)> {
        match self {
            Self::Normalized(term) => find_normalized_term_ranges(text, term),
            Self::Literal(literal) => literal.match_ranges(text),
        }
    }
}

/// The number of top-ranked results the session list builds evidence for.
pub const MAX_EVIDENCE_ROWS: usize = 200;

/// The evidence the session list shows under its first [`MAX_EVIDENCE_ROWS`]
/// search results, keyed by conversation index, built in parallel across
/// results. `ranked_results` holds the result indices in rank order; `texts`
/// holds the search texts read into memory so far. Under the window
/// `searchable` was built for, each result's evidence reads its messages
/// inside the window.
pub fn build_session_list_evidence<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    texts: &SearchTextsInMemory,
    ranked_results: &[usize],
    parsed: &ParsedQuery,
) -> HashMap<usize, LexicalEvidence> {
    ranked_results
        .par_iter()
        .take(MAX_EVIDENCE_ROWS)
        .filter_map(|&index| {
            let conversation = conversations[index].borrow();
            build_lexical_evidence(
                conversation,
                texts.get(conversation),
                searchable[index]
                    .messages_inside_window()
                    .map(|runs| &**runs),
                parsed,
            )
            .map(|evidence| (index, evidence))
        })
        .collect()
}

/// The evidence for `conversation` in its search texts: its row's title and
/// summary, then `texts`, those held in memory. A conversation not in the
/// session cache reads its own texts in place of `texts`: its `full_text`,
/// the dialogue, then its `agent_search_text` and
/// `thinking_and_tool_call_text`. A cached conversation without texts in
/// memory reads its title and summary alone. The texts after the dialogue
/// are read only when some query term doesn't have a hit in the title, the
/// summary or the dialogue.
///
/// Given `messages_inside_window`, the texts after the title and summary are
/// those of the messages inside the window, and the evidence's preview is
/// the first of their texts ([`LexicalEvidence::preview`]). Under a window
/// the evidence is returned without a context range too, for its preview.
pub fn build_lexical_evidence(
    conversation: &Conversation,
    texts: Option<&SessionSearchTexts>,
    messages_inside_window: Option<&[MessageRange]>,
    parsed: &ParsedQuery,
) -> Option<LexicalEvidence> {
    let specs = evidence_specs(parsed);
    if specs.is_empty() {
        return None;
    }
    let (body, dialogue_ranges) = evidence_body(conversation, texts, messages_inside_window);
    let mut evidence = LexicalEvidence {
        title_and_summary: conversation
            .title_and_summary_texts()
            .map(str::to_owned)
            .collect(),
        body,
        context_ranges: Vec::new(),
        window_literal_hits: None,
    };
    let dialogue = |range: Range<usize>| match &evidence.body {
        Some(body) => &body.text[range],
        None => &conversation.full_text[range],
    };
    let dialogue_end = SeparatedTexts::new(
        evidence
            .title_and_summary()
            .chain(dialogue_ranges.into_iter().map(dialogue)),
    )
    .len();
    let texts = evidence.texts(conversation);
    let hits = find_hits_dialogue_first(&texts, dialogue_end, &specs);
    let ranges = select_context_ranges(&texts, &hits, evidence.preview(conversation), &specs);
    let is_body_under_window = evidence
        .body
        .as_ref()
        .is_some_and(|body| body.window_preview.is_some());
    if is_body_under_window {
        evidence.window_literal_hits = Some(literal_hits(&specs, &hits));
    }
    match ranges {
        Some(ranges) => evidence.context_ranges = ranges,
        None if messages_inside_window.is_some() => {}
        None => return None,
    }
    Some(evidence)
}

/// The texts the evidence for `conversation` reads after its title and
/// summary, as [`build_lexical_evidence`] chooses them, with the ranges of
/// those texts holding the dialogue. `None` for the conversation's whole
/// texts: a row not in the session cache without a window, or a cached row
/// without texts in memory.
fn evidence_body(
    conversation: &Conversation,
    texts: Option<&SessionSearchTexts>,
    messages_inside_window: Option<&[MessageRange]>,
) -> (Option<EvidenceBody>, Vec<Range<usize>>) {
    match (texts, messages_inside_window) {
        (Some(texts), None) => (
            Some(EvidenceBody {
                text: Arc::clone(texts.joined()),
                text_ranges: iter::once(0..texts.joined().len()).collect(),
                window_preview: None,
            }),
            iter::once(0..texts.dialogue().len()).collect(),
        ),
        (Some(texts), Some(messages)) => {
            let runs = texts.joined_runs_of_messages(messages);
            let dialogue_ranges = runs.text_ranges[..runs.dialogue_runs].to_vec();
            (
                Some(EvidenceBody {
                    text: Arc::clone(texts.joined()),
                    text_ranges: runs.text_ranges,
                    window_preview: Some(runs.preview.unwrap_or_default()),
                }),
                dialogue_ranges,
            )
        }
        (None, Some(messages)) if conversation.cached_session.is_none() => {
            let body = window_body(conversation, messages);
            let dialogue_ranges = body.text_ranges.first().cloned().into_iter().collect();
            (Some(body), dialogue_ranges)
        }
        (None, _) => (None, iter::once(0..conversation.full_text.len()).collect()),
    }
}

/// The fields of [`Conversation::texts_of`] a window's preview is read from:
/// the dialogue, then the sub-agents' text.
const PREVIEWED_FIELDS: usize = 2;

/// The body of the evidence for `conversation`, a row not in the session
/// cache, under a window: its own texts of `messages`, the messages inside
/// the window.
fn window_body(conversation: &Conversation, messages: &[MessageRange]) -> EvidenceBody {
    let fields = conversation.texts_of(messages).into_array();
    let mut text = String::with_capacity(fields.iter().map(|field| field.len()).sum());
    let mut text_ranges = Vec::new();
    for field in &fields {
        // A message's text starts with its separator unless it opens the
        // field (`MessageStarts`).
        let field = field
            .strip_prefix(PADDED_MESSAGE_SEPARATOR)
            .unwrap_or(field);
        let start = text.len();
        text.push_str(field);
        text_ranges.push(start..text.len());
    }
    let first_text = |range: &Range<usize>| {
        let field = &text[range.clone()];
        let end = field.find(PADDED_MESSAGE_SEPARATOR).unwrap_or(field.len());
        range.start..range.start + end
    };
    let window_preview = text_ranges[..PREVIEWED_FIELDS]
        .iter()
        .find(|range| !range.is_empty())
        .map(first_text)
        .unwrap_or_default();
    EvidenceBody {
        text: Arc::from(text),
        text_ranges: text_ranges.into_boxed_slice(),
        window_preview: Some(window_preview),
    }
}

fn evidence_specs(parsed: &ParsedQuery) -> Vec<EvidenceSpec> {
    let unquoted = parsed.unquoted();
    let unquoted_terms = unquoted.split_whitespace().collect::<Vec<_>>();
    let identifier_literals = unquoted_terms
        .iter()
        .copied()
        .filter(|term| term.contains('_'))
        .map(|term| EvidenceSpec::Literal(Literal::new(term.to_string())));
    let normalized_query = unquoted_terms
        .iter()
        .copied()
        .filter(|term| !term.contains('_'))
        .collect::<Vec<_>>()
        .join(" ");
    let normalized = normalize_for_search(&normalized_query)
        .split_whitespace()
        .map(|term| EvidenceSpec::Normalized(term.to_string()))
        .collect::<Vec<_>>();

    dedupe_specs(
        &normalized
            .into_iter()
            .chain(identifier_literals)
            .chain(parsed.literals().iter().cloned().map(EvidenceSpec::Literal))
            .collect::<Vec<_>>(),
    )
}

fn dedupe_specs(specs: &[EvidenceSpec]) -> Vec<EvidenceSpec> {
    let mut deduped = Vec::new();
    for spec in specs {
        let (text, is_literal) = spec.key();
        if !deduped.iter().any(|existing: &EvidenceSpec| {
            let (existing_text, existing_is_literal) = existing.key();
            existing_is_literal == is_literal && existing_text.eq_ignore_ascii_case(text)
        }) {
            deduped.push(spec.clone());
            if deduped.len() == MAX_CONTEXT_SPECS {
                break;
            }
        }
    }
    deduped
}

/// Each literal of `specs` with the ranges of its hits among `hits`.
fn literal_hits(specs: &[EvidenceSpec], hits: &[TermHit]) -> Vec<LiteralHits> {
    specs
        .iter()
        .enumerate()
        .filter_map(|(term_idx, spec)| match spec {
            EvidenceSpec::Literal(literal) => Some(LiteralHits {
                text: literal.text().to_owned(),
                ranges: hits
                    .iter()
                    .filter(|hit| hit.term_idx == term_idx)
                    .map(|hit| (hit.start, hit.end))
                    .collect(),
            }),
            EvidenceSpec::Normalized(_) => None,
        })
        .collect()
}

/// The context ranges in `texts` of `all_hits`, the hits of `specs` in them
/// ([`find_hits_dialogue_first`]).
fn select_context_ranges(
    texts: &SeparatedTexts<'_>,
    all_hits: &[TermHit],
    preview: &str,
    specs: &[EvidenceSpec],
) -> Option<Vec<(usize, usize)>> {
    let mut missing_mask: SpecMask = 0;
    let mut missing_count = 0u32;
    for (i, spec) in specs.iter().enumerate() {
        if !spec.has_match(preview) {
            missing_mask |= 1 << i;
            missing_count += 1;
        }
    }

    if all_hits.is_empty() {
        return None;
    }

    if missing_count == 0 {
        let preview_hit_count = find_spec_hits(&[(0, preview)], specs).len();
        if all_hits.len() <= preview_hit_count {
            return None;
        }
    }

    let hit_spans: Vec<(usize, usize, usize)> = all_hits
        .iter()
        .map(|hit| (hit.start, hit.end, hit.term_idx))
        .collect();
    select_hidden_context_ranges(texts, &hit_spans, missing_mask, missing_count)
}

pub(crate) fn select_hidden_context_ranges(
    full_text: &SeparatedTexts<'_>,
    hits: &[(usize, usize, usize)],
    missing_mask: SpecMask,
    missing_count: u32,
) -> Option<Vec<(usize, usize)>> {
    let merge_gap_bytes: usize = 50;
    let max_cluster_span_bytes: usize = 200;
    let max_clusters: usize = 3;

    if hits.is_empty() {
        return None;
    }

    let mut clusters: Vec<HitCluster> = Vec::new();
    for &(start, end, term_idx) in hits {
        let term_bit: SpecMask = 1 << term_idx;
        let is_missing = (missing_mask & term_bit) != 0;
        let mut extended = false;

        if let Some(last) = clusters.last_mut() {
            let close_enough = start <= last.end.saturating_add(merge_gap_bytes);
            let new_end = last.end.max(end);
            let new_span = new_end.saturating_sub(last.start);
            if close_enough && new_span <= max_cluster_span_bytes {
                if term_idx != last.last_term_idx && start >= last.last_hit_end {
                    let gap = full_text.slice(last.last_hit_end..start);
                    if !gap.is_empty() && gap.chars().all(|c| !c.is_alphanumeric()) {
                        last.adjacent_pairs += 1;
                    }
                }

                last.end = new_end;
                last.unique_terms |= term_bit;
                if is_missing {
                    last.missing_terms |= term_bit;
                }
                last.last_hit_end = end;
                last.last_term_idx = term_idx;
                extended = true;
            }
        }

        if !extended {
            clusters.push(HitCluster {
                start,
                end,
                unique_terms: term_bit,
                missing_terms: if is_missing { term_bit } else { 0 },
                adjacent_pairs: 0,
                last_hit_end: end,
                last_term_idx: term_idx,
            });
        }
    }

    if missing_count > 0 {
        clusters.retain(|cluster| cluster.missing_count() > 0);
    }
    if clusters.is_empty() {
        return None;
    }

    clusters.sort_unstable_by(|a, b| {
        b.missing_count()
            .cmp(&a.missing_count())
            .then_with(|| b.adjacent_pairs.cmp(&a.adjacent_pairs))
            .then_with(|| b.unique_count().cmp(&a.unique_count()))
            .then_with(|| a.span().cmp(&b.span()))
            .then_with(|| a.start.cmp(&b.start))
    });

    let mut selected: Vec<HitCluster> = Vec::new();
    let mut covered_missing: SpecMask = 0;

    for cluster in &clusters {
        if selected.len() >= max_clusters {
            break;
        }
        let new_missing = cluster.missing_terms & !covered_missing;
        if new_missing != 0 {
            covered_missing |= cluster.missing_terms;
            selected.push(cluster.clone());
        }
    }

    for cluster in &clusters {
        if selected.len() >= max_clusters {
            break;
        }
        if !selected
            .iter()
            .any(|selected| selected.start == cluster.start && selected.end == cluster.end)
        {
            selected.push(cluster.clone());
        }
    }

    selected.sort_unstable_by_key(|cluster| cluster.start);
    Some(
        selected
            .into_iter()
            .map(|cluster| (cluster.start, cluster.end))
            .collect(),
    )
}

/// Every spec's hits in `texts` before `dialogue_end`, sorted by start. When
/// some spec doesn't have a hit there, also every spec's hits from
/// `dialogue_end` on, in the other fields' texts: reading those texts for a
/// query the dialogue matches would add their size to the context line's
/// time.
fn find_hits_dialogue_first(
    texts: &SeparatedTexts<'_>,
    dialogue_end: usize,
    specs: &[EvidenceSpec],
) -> Vec<TermHit> {
    let (through_dialogue, other_fields): (Vec<_>, Vec<_>) = texts
        .texts()
        .map(|(offset, text)| {
            let (before, after) =
                text.split_at(dialogue_end.saturating_sub(offset).min(text.len()));
            ((offset, before), (offset + before.len(), after))
        })
        .unzip();
    let mut hits = find_spec_hits(&through_dialogue, specs);
    let specs_hit = hits
        .iter()
        .fold(0, |specs_hit: SpecMask, hit| specs_hit | 1 << hit.term_idx);
    if (specs_hit.count_ones() as usize) < specs.len() {
        hits.extend(find_spec_hits(&other_fields, specs));
    }
    hits.sort_unstable_by_key(|hit| hit.start);
    hits
}

/// Every spec's hits in `texts`, each with its offset, in the specs' order.
/// Each text is searched on its own: a hit doesn't cross a separator.
fn find_spec_hits(texts: &[(usize, &str)], specs: &[EvidenceSpec]) -> Vec<TermHit> {
    let mut hits = Vec::new();
    for (term_idx, spec) in specs.iter().enumerate() {
        for &(offset, text) in texts {
            hits.extend(spec.ranges(text).into_iter().map(|(start, end)| TermHit {
                start: offset + start,
                end: offset + end,
                term_idx,
            }));
        }
    }
    hits
}

fn find_first_normalized_match(text: &str, term: &str) -> Option<(usize, usize)> {
    find_normalized_term_ranges(text, term).into_iter().next()
}

/// The byte range of each match of `term` in `text`, left to right and not
/// overlapping. Each text character matches `term`'s character it
/// normalises to. A term starting with an alphanumeric character matches
/// only at the start of a word.
///
/// A term of ASCII characters that normalise to themselves is found by a
/// byte search, except in the whitespace-bounded span around each character
/// outside ASCII that normalises to one of the term's letters: that span is
/// read character by character. Valid for terms without whitespace: each
/// span ends at whitespace.
fn find_normalized_term_ranges(text: &str, term: &str) -> Vec<(usize, usize)> {
    let is_found_by_bytes = term.bytes().all(|byte| {
        byte.is_ascii_graphic() && normalize_evidence_char(char::from(byte)) == char::from(byte)
    });
    if !is_found_by_bytes {
        return find_term_ranges_each_char(text, term);
    }
    let capitals = NonAsciiCapitals::matchable_by(term.as_bytes());
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(capital) = capitals.first_in(&text[from..]).map(|at| from + at) {
        let span = whitespace_bounded_span(text, from, capital);
        push_ranges_at(
            &mut ranges,
            from,
            find_ascii_term_ranges(&text[from..span.start], term),
        );
        push_ranges_at(
            &mut ranges,
            span.start,
            find_term_ranges_each_char(&text[span.clone()], term),
        );
        from = span.end;
    }
    push_ranges_at(
        &mut ranges,
        from,
        find_ascii_term_ranges(&text[from..], term),
    );
    ranges
}

/// The span of `text` around byte `at` without whitespace: from just after
/// the last whitespace character between `from` and `at`, or from `from`,
/// to the next whitespace character, or the end.
fn whitespace_bounded_span(text: &str, from: usize, at: usize) -> Range<usize> {
    let start = text[from..at]
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(from, |(index, ch)| from + index + ch.len_utf8());
    let end = text[at..]
        .find(char::is_whitespace)
        .map_or(text.len(), |index| at + index);
    start..end
}

/// Adds `found`, ranges in a slice starting at byte `offset`, to `ranges`.
fn push_ranges_at(ranges: &mut Vec<(usize, usize)>, offset: usize, found: Vec<(usize, usize)>) {
    ranges.extend(
        found
            .into_iter()
            .map(|(start, end)| (offset + start, offset + end)),
    );
}

/// [`find_normalized_term_ranges`] for a term of ASCII characters that
/// normalise to themselves, in a text without a character outside ASCII
/// that normalises to one of them: a byte search ignoring ASCII case.
fn find_ascii_term_ranges(text: &str, term: &str) -> Vec<(usize, usize)> {
    let finder = AsciiCaselessFinder::new(term.as_bytes());
    let starts_alphanumeric = term.starts_with(|ch: char| ch.is_alphanumeric());
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(start) = finder.find(text.as_bytes(), from) {
        if starts_alphanumeric && !is_word_start(text, start) {
            from = start + 1;
            continue;
        }
        let end = start + term.len();
        ranges.push((start, end));
        from = end;
    }
    ranges
}

fn find_term_ranges_each_char(text: &str, term: &str) -> Vec<(usize, usize)> {
    let term_chars: Vec<char> = term.chars().collect();
    if term_chars.is_empty() {
        return Vec::new();
    }

    let query_starts_alnum = term_chars[0].is_alphanumeric();
    let mut ranges = Vec::new();
    let mut prev_is_alnum = false;
    let mut iter = text.char_indices().peekable();

    while let Some(&(byte_start, ch)) = iter.peek() {
        let norm_ch = normalize_evidence_char(ch);
        let is_alnum = ch.is_alphanumeric();
        let valid_start = !query_starts_alnum || !prev_is_alnum;

        if valid_start && norm_ch == term_chars[0] {
            let mut lookahead = iter.clone();
            lookahead.next();
            let mut matched = true;
            let mut end_byte = byte_start + ch.len_utf8();

            for &query_char in term_chars.iter().skip(1) {
                if let Some(&(_, next_ch)) = lookahead.peek() {
                    let next_norm = normalize_evidence_char(next_ch);
                    end_byte += next_ch.len_utf8();
                    lookahead.next();
                    if next_norm != query_char {
                        matched = false;
                        break;
                    }
                } else {
                    matched = false;
                    break;
                }
            }

            if matched {
                ranges.push((byte_start, end_byte));
                for _ in 0..term_chars.len().saturating_sub(1) {
                    iter.next();
                }
                prev_is_alnum = term_chars.last().is_some_and(|c| c.is_alphanumeric());
                iter.next();
                continue;
            }
        }

        prev_is_alnum = is_alnum;
        iter.next();
    }

    ranges
}

fn normalize_evidence_char(ch: char) -> char {
    if ch == '_' || ch == '-' || ch == '/' {
        ' '
    } else {
        ch.to_lowercase().next().unwrap_or(ch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, TimeZone};
    use std::path::PathBuf;

    fn conversation(preview: &str, full_text: &str) -> Conversation {
        Conversation {
            source: crate::history::Source::Claude,
            subagents: Vec::new(),
            session_id: "session".to_owned(),
            path: PathBuf::from("/tmp/session.jsonl"),
            index: 0,
            timestamp: Local.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
            preview: preview.to_string(),
            preview_first: preview.to_string(),
            preview_last: preview.to_string(),
            full_text: full_text.to_string(),
            agent_search_text: String::new(),
            thinking_and_tool_call_text: String::new(),
            semantic_turns: vec![full_text.to_string()],
            semantic_turn_ranges: vec![crate::agent::refs::MessageRange::single(1)],
            search_text_lower: normalize_for_search(full_text),
            project_name: None,
            project_path: None,
            cwd: None,
            message_count: 1,
            message_times: crate::history::MessageTimes::default(),
            message_text_starts: crate::history::MessageTextStarts::default(),
            assistant_messages: 1,
            parse_errors: Vec::new(),
            summary: None,
            custom_title: None,
            external_title: None,
            model: None,
            total_tokens: 0,
            duration_minutes: None,
            fingerprint: None,
            has_transient_read_error: false,
            is_missing_earlier_turns: false,
            cached_session: None,
            cache_address: None,
            publication: crate::history::sqlite_cache::Publication::Unpublished {
                discovered: Vec::new(),
            },
        }
    }

    const TERMS: [&str; 14] = [
        "cache", "i", "k", "kit", "is", "a", "1st", ".rs", "c++", "über", "x", "session", "tool",
        "answer",
    ];

    fn assert_term_ranges_match_reading_each_character(text: &str, context: &str) {
        for term in TERMS {
            assert_eq!(
                find_normalized_term_ranges(text, term),
                find_term_ranges_each_char(text, term),
                "{term:?} in {context}: the ranges are those reading each character finds"
            );
        }
    }

    #[test]
    fn term_ranges_are_those_reading_each_character_finds() {
        let texts = [
            "",
            "x",
            "cache",
            "CACHE",
            "mycache cache_x Cache-y /cache cAcHe",
            "Caché cache中 中cache éCACHE cache",
            "\u{130}s is IS i\u{307}s",
            "\u{212A}it kit KIT k",
            "a.rs b.RS .rs",
            "c++ C++ cc++",
            "über ÜBER uber",
            "1st 21st 1ST",
            "aaa a-a a_a a/a",
        ];
        for text in texts {
            assert_term_ranges_match_reading_each_character(text, &format!("{text:?}"));
        }
    }

    #[test]
    fn term_ranges_in_every_providers_fixture_are_those_reading_each_character_finds() {
        for session in crate::history::provider::contract_tests::every_record_sessions() {
            let row = &session.row;
            for text in [
                &row.full_text,
                &row.preview,
                &row.agent_search_text,
                &row.thinking_and_tool_call_text,
            ] {
                assert_term_ranges_match_reading_each_character(text, row.source.label());
            }
        }
    }

    #[test]
    fn term_ranges_around_capitals_outside_ascii_are_those_reading_each_character_finds() {
        let separator = crate::history::message_texts::PADDED_MESSAGE_SEPARATOR;
        let bodies = [
            "\u{130}s is IS kit cache".to_owned(),
            "cache kit is \u{130}".to_owned(),
            "cache kit\u{212A} is k".to_owned(),
            format!("cache is{separator}\u{130}s kit"),
            format!("is \u{212A}it{separator}kit cache"),
            "x\u{130}s\u{212A}it\u{130}cache\u{212A} is kit".to_owned(),
            "\u{130}\u{130} \u{212A}\u{212A} session tool \u{130}s".to_owned(),
            "session.rs\u{130}cache-kit_\u{212A}it".to_owned(),
            "is kit cache session answer 1st".to_owned(),
        ];
        for body in &bodies {
            assert_term_ranges_match_reading_each_character(body, &format!("{body:?}"));
        }
    }

    #[test]
    fn every_providers_fixture_with_capitals_outside_ascii_gives_ranges_reading_each_character_finds()
     {
        for session in crate::history::provider::contract_tests::every_record_sessions() {
            let text = &session.row.full_text;
            let middle = (text.len() / 2..=text.len())
                .find(|index| text.is_char_boundary(*index))
                .unwrap_or(text.len());
            let body = format!(
                "\u{130}s {}\u{212A}it\u{130}{} kit\u{212A}",
                &text[..middle],
                &text[middle..]
            );
            assert_term_ranges_match_reading_each_character(&body, session.row.source.label());
        }
    }

    #[test]
    fn titled_rows_context_line_is_that_of_its_title_and_summary_joined_ahead_of_its_text() {
        let body = "a body that mentions deepgram, then audio_generation and plans";
        let mut titled = conversation("unrelated preview", body);
        titled.custom_title = Some("Deepgram plans".to_owned());
        titled.summary = Some("audio generation notes".to_owned());
        let mut joined_text = String::new();
        for text in ["Deepgram plans", "audio generation notes", body] {
            crate::history::message_texts::push_separated(&mut joined_text, text);
        }
        let joined = conversation("unrelated preview", &joined_text);
        let line = |row: &Conversation, query: &str| {
            let evidence = build_lexical_evidence(row, None, None, &ParsedQuery::parse(query))?;
            crate::search::preview::build_context_segments_from_ranges(
                &evidence.texts(row),
                &evidence.context_ranges,
                40,
            )
        };

        for query in [
            "deepgram",
            "plans",
            "notes body",
            "generation",
            "\"audio_generation\"",
            "plans audio",
        ] {
            let expected = line(&joined, query);
            assert!(expected.is_some(), "{query:?} finds a context line");
            assert_eq!(
                line(&titled, query),
                expected,
                "{query:?}: the context line reads the titles ahead of the text"
            );
        }
    }

    #[test]
    fn other_fields_hits_are_read_only_when_some_term_doesnt_hit_through_the_dialogue() {
        let separator = crate::history::message_texts::PADDED_MESSAGE_SEPARATOR;
        let dialogue = "asked about the cache";
        let body = format!("{dialogue}{separator}Bash: cargo cache --needle");
        let texts = SeparatedTexts::new(["Cache title", body.as_str()]);
        let dialogue_end = texts.len() - (body.len() - dialogue.len());
        for (query, through_dialogue, in_other_fields) in [
            ("cache", 2, 0),
            ("title asked", 2, 0),
            ("cache needle", 2, 2),
            ("\"--needle\"", 0, 1),
            ("cache absent", 2, 1),
        ] {
            let specs = evidence_specs(&ParsedQuery::parse(query));
            let hits = find_hits_dialogue_first(&texts, dialogue_end, &specs);
            let starts = hits.iter().map(|hit| hit.start).collect::<Vec<_>>();
            assert!(
                starts.is_sorted(),
                "{query:?}: the hits are sorted by start: {starts:?}"
            );
            let hits_through_dialogue = starts.iter().filter(|start| **start < dialogue_end);
            assert_eq!(
                (
                    hits_through_dialogue.count(),
                    starts
                        .iter()
                        .filter(|start| **start >= dialogue_end)
                        .count()
                ),
                (through_dialogue, in_other_fields),
                "{query:?}: the other fields' hits are read only when a term doesn't hit in \
                 the title or the dialogue: {starts:?}"
            );
        }
    }

    #[test]
    fn dialogue_first_rule_holds_for_the_most_specs_a_context_line_reads() {
        let separator = crate::history::message_texts::PADDED_MESSAGE_SEPARATOR;
        let terms = (0..MAX_CONTEXT_SPECS + 6)
            .map(|term| format!("term{term}x"))
            .collect::<Vec<_>>();
        let specs = dedupe_specs(
            &terms
                .iter()
                .cloned()
                .map(EvidenceSpec::Normalized)
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            specs.len(),
            MAX_CONTEXT_SPECS,
            "a context line reads the first {MAX_CONTEXT_SPECS} specs"
        );
        let last = MAX_CONTEXT_SPECS - 1;
        for (terms_in_dialogue, in_other_fields) in [(MAX_CONTEXT_SPECS, 0), (last, 2)] {
            let dialogue = terms[..terms_in_dialogue].join(" ");
            let body = format!("{dialogue}{separator}{} {}", terms[0], terms[last]);
            let texts = SeparatedTexts::new([body.as_str()]);
            let hits = find_hits_dialogue_first(&texts, dialogue.len(), &specs);
            assert_eq!(
                hits.iter()
                    .filter(|hit| hit.start >= dialogue.len())
                    .count(),
                in_other_fields,
                "{terms_in_dialogue} of {MAX_CONTEXT_SPECS} specs hit in the dialogue: the other \
                 fields' hits are read only when a spec doesn't hit in the dialogue"
            );
        }
    }

    #[test]
    fn evidence_under_window_reads_and_previews_messages_inside_it() {
        use crate::search::test_fixtures::{
            october, timed_messages_conversation, window_on_october_10, with_agent_texts,
        };
        let mut row = timed_messages_conversation(
            &[
                ("start the work", october(9, 9)),
                ("check the samples", october(10, 9)),
                ("note the depth", october(10, 10)),
            ],
            None,
        );
        row.summary = Some("Quarry survey notes".to_owned());
        row.preview = "start the work".to_owned();
        let messages = row.message_times.ranges_within(&window_on_october_10());
        let shown = |query: &str| {
            let evidence =
                build_lexical_evidence(&row, None, Some(&messages), &ParsedQuery::parse(query))
                    .expect("evidence under a window is built for its preview");
            let line = crate::search::preview::build_context_segments_from_ranges(
                &evidence.texts(&row),
                &evidence.context_ranges,
                80,
            );
            (line, evidence.preview(&row).to_owned())
        };

        let (line, preview) = shown("quarry");
        assert!(
            line.as_deref().is_some_and(
                |line| line.contains("check the samples") && !line.contains("start the work")
            ),
            "the summary's line goes on with the messages inside the window: {line:?}"
        );
        assert_eq!(preview, "check the samples");
        assert_eq!(
            shown("work"),
            (None, "check the samples".to_owned()),
            "a term outside the window doesn't give a line; the preview is the window's \
             first message"
        );
        let (line, _) = shown("depth");
        assert!(
            line.as_deref()
                .is_some_and(|line| line.contains("note the depth")),
            "a term inside the window gives its line: {line:?}"
        );

        let mut subagents_only = with_agent_texts(
            timed_messages_conversation(
                &[("start the work", october(9, 9)), ("", october(10, 9))],
                None,
            ),
            &["", "map the site"],
            &[],
        );
        subagents_only.summary = Some("Quarry survey notes".to_owned());
        let messages = subagents_only
            .message_times
            .ranges_within(&window_on_october_10());
        let evidence = build_lexical_evidence(
            &subagents_only,
            None,
            Some(&messages),
            &ParsedQuery::parse("quarry"),
        )
        .expect("evidence under a window is built for its preview");
        assert_eq!(
            evidence.preview(&subagents_only),
            "map the site",
            "without the dialogue inside the window, the preview is a sub-agent's first text"
        );
    }

    #[test]
    fn unquoted_body_match_produces_context_range() {
        let parsed = ParsedQuery::parse("deepgram");
        let conversation = conversation(
            "unrelated preview",
            "unrelated preview followed by hidden deepgram evidence",
        );

        let evidence = build_lexical_evidence(&conversation, None, None, &parsed).unwrap();

        assert_eq!(evidence.context_ranges.len(), 1);
        let (start, end) = evidence.context_ranges[0];
        assert!(conversation.full_text[start..end].contains("deepgram"));
    }

    #[test]
    fn quoted_literal_preserves_exact_punctuation() {
        let parsed = ParsedQuery::parse("\"audio_generation\"");
        let conversation = conversation(
            "audio generation normalized preview",
            "audio generation normalized preview and exact audio_generation evidence",
        );

        let evidence = build_lexical_evidence(&conversation, None, None, &parsed).unwrap();

        let (start, end) = evidence.context_ranges[0];
        assert_eq!(&conversation.full_text[start..end], "audio_generation");
    }

    #[test]
    fn unquoted_identifier_evidence_preserves_exact_punctuation() {
        let parsed = ParsedQuery::parse("api_key");
        let conversation = conversation(
            "api key normalized preview",
            "api key normalized preview and exact api_key evidence",
        );

        let evidence = build_lexical_evidence(&conversation, None, None, &parsed).unwrap();

        let snippets = evidence
            .context_ranges
            .iter()
            .map(|(start, end)| &conversation.full_text[*start..*end])
            .collect::<Vec<_>>();
        assert!(snippets.iter().any(|snippet| snippet.contains("api_key")));
    }

    #[test]
    fn mixed_query_can_surface_unquoted_and_literal_ranges() {
        let parsed = ParsedQuery::parse("hidden_unquoted \"exact_literal\"");
        let full_text = format!("hidden_unquoted {} exact_literal", "x ".repeat(120));
        let conversation = conversation("visible preview", &full_text);

        let evidence = build_lexical_evidence(&conversation, None, None, &parsed).unwrap();
        let snippets = evidence
            .context_ranges
            .iter()
            .map(|(start, end)| &conversation.full_text[*start..*end])
            .collect::<Vec<_>>();

        assert!(
            snippets
                .iter()
                .any(|snippet| snippet.contains("hidden_unquoted"))
        );
        assert!(
            snippets
                .iter()
                .any(|snippet| snippet.contains("exact_literal"))
        );
    }
}
