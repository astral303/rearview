use crate::agent::refs::MessageRange;
use crate::agent::sanitize::sanitize_agent_text;
use crate::agent::time_span::TimeSpan;
use crate::agent::transcript::{
    AgentMessage, AgentMessagePart, AgentTranscript, agent_part_text, truncate_chars,
};
use crate::agent::visibility::ContentVisibility;
use crate::parallel::ParallelThreshold;
use crate::search::SearchOrigin;
use crate::search::hit_lines::{HitLine, HitLines, LinePlace, ResultPlace};
use crate::search::literal::Literal;
use crate::search::query::ParsedQuery;
use crate::text_match::{contains_cjk, contains_prefix_match, normalize_for_search};
use crate::time_filter::TimeFilter;
use chrono::{DateTime, Local};
use rayon::prelude::*;
use std::cmp::Ordering;

const MAX_PREVIEW_CHARS: usize = 160;

/// The characters a preview shows of a tool call's first line before the
/// hit's line.
const CALL_LINE_CHARS: usize = 40;

/// The characters a preview shows before a line's first term.
const CHARS_BEFORE_TERM: usize = 40;

/// The facts of a hit's line its record shows, `origin=` and `terms=`, and
/// the line's place among its session's hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineFacts {
    pub origin: SearchOrigin,
    pub place: LinePlace,
    /// The count of the query's terms the line contains.
    pub terms: usize,
    /// The count of the query's terms.
    pub term_count: usize,
    /// The tool result the line is in, whose call's first line the preview
    /// doesn't show yet.
    pub result: Option<ResultPlace>,
}

impl LineFacts {
    /// The key a session's hits sort by first: the session list's line,
    /// then the other stops, then the lines of messages without a stop,
    /// each by origin precedence, then hits without a line.
    pub fn order_of(line: Option<Self>) -> (bool, Option<(LinePlace, usize)>) {
        (
            line.is_none(),
            line.map(|line| (line.place, line.origin.index())),
        )
    }
}

/// Messages per rayon task when a transcript's messages run on the pool.
const MESSAGES_PER_TASK: usize = 32;

/// `items` filtered and mapped by `keep`, in order: on the rayon pool when
/// `parallel` admits their count.
fn filter_map_messages<T: Send, R: Send>(
    items: Vec<T>,
    parallel: ParallelThreshold,
    keep: impl Fn(T) -> Option<R> + Sync + Send,
) -> Vec<R> {
    if parallel.runs_in_parallel(items.len()) {
        items
            .into_par_iter()
            .with_min_len(MESSAGES_PER_TASK)
            .filter_map(keep)
            .collect()
    } else {
        items.into_iter().filter_map(keep).collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentHitSource {
    Dialogue,
    Tool,
    Thinking,
}

pub type AgentHitRenderOptions = ContentVisibility;

#[derive(Clone, Debug, PartialEq)]
pub struct AgentSearchHit {
    pub conversation_ref: Option<String>,
    pub score: f64,
    pub source: AgentHitSource,
    pub preview: String,
    pub hit_range: MessageRange,
    pub render_options: AgentHitRenderOptions,
    /// The line the preview shows; `None` for a session without texts read,
    /// a message without a line containing a term, or a message whose own
    /// line the limit of hits per session drops.
    pub line: Option<LineFacts>,
}

impl AgentSearchHit {
    /// Shows `line`, of a query of `term_count` terms, as the preview.
    fn show_line(&mut self, line: &HitLine, term_count: usize) {
        self.preview = line_preview(line);
        self.line = Some(LineFacts {
            origin: line.origin,
            place: line.place,
            terms: line.terms,
            term_count,
            result: line.result,
        });
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentRetrievalOptions {
    pub limit: usize,
    /// The message count at which a transcript's messages are segmented and
    /// matched on the rayon pool.
    pub parallel: ParallelThreshold,
    /// Hits come only from the messages inside it.
    pub window: TimeFilter,
}

impl Default for AgentRetrievalOptions {
    fn default() -> Self {
        Self {
            limit: 10,
            parallel: ParallelThreshold::DEFAULT,
            window: TimeFilter::default(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct AgentTranscriptSearchTarget<'a> {
    /// The session's messages: every one, or at least every message holding
    /// the query's terms.
    pub transcript: &'a AgentTranscript,
    pub conversation_ref: Option<&'a str>,
    pub timestamp: Option<DateTime<Local>>,
    /// The lines of the session's messages; a message containing a stop is
    /// a hit whichever terms it contains.
    pub lines: Option<&'a HitLines>,
}

impl<'a> AgentTranscriptSearchTarget<'a> {
    /// A target holding every message of `transcript`, without lines.
    pub fn whole(
        transcript: &'a AgentTranscript,
        conversation_ref: Option<&'a str>,
        timestamp: Option<DateTime<Local>>,
    ) -> Self {
        Self {
            transcript,
            conversation_ref,
            timestamp,
            lines: None,
        }
    }
}

#[derive(Clone, Debug)]
struct Segment {
    message_ordinal: usize,
    source: AgentHitSource,
    render_options: AgentHitRenderOptions,
    text: String,
}

#[derive(Clone, Copy, Debug)]
struct MatchRange {
    start: usize,
    end: usize,
    term_index: usize,
    source: AgentHitSource,
    render_options: AgentHitRenderOptions,
}

#[derive(Clone, Debug)]
struct Candidate {
    hit: AgentSearchHit,
    timestamp: Option<DateTime<Local>>,
    message_ordinal: usize,
    first_offset: usize,
}

#[cfg(test)]
pub fn retrieve_agent_hits(
    transcript: &AgentTranscript,
    query: &str,
    options: AgentRetrievalOptions,
) -> Vec<AgentSearchHit> {
    retrieve_agent_hits_for_target(
        AgentTranscriptSearchTarget::whole(transcript, None, None),
        query,
        options,
    )
}

pub fn retrieve_agent_hits_for_target(
    target: AgentTranscriptSearchTarget<'_>,
    query: &str,
    options: AgentRetrievalOptions,
) -> Vec<AgentSearchHit> {
    retrieve_agent_hit_candidates(target, query, options)
        .into_iter()
        .map(|candidate| candidate.hit)
        .collect()
}

#[cfg(test)]
pub fn retrieve_agent_hits_for_targets(
    targets: &[AgentTranscriptSearchTarget<'_>],
    query: &str,
    options: AgentRetrievalOptions,
) -> Vec<AgentSearchHit> {
    let mut candidates = targets
        .iter()
        .flat_map(|target| retrieve_agent_hit_candidates(*target, query, options))
        .collect::<Vec<_>>();
    let prefer_dialogue = ParsedQuery::parse(query).is_quoted_only();
    sort_candidates(&mut candidates, prefer_dialogue);
    candidates.truncate(options.limit);
    candidates
        .into_iter()
        .map(|candidate| candidate.hit)
        .collect()
}

fn retrieve_agent_hit_candidates(
    target: AgentTranscriptSearchTarget<'_>,
    query: &str,
    options: AgentRetrievalOptions,
) -> Vec<Candidate> {
    if options.limit == 0 || target.transcript.messages.is_empty() {
        return Vec::new();
    }

    let parsed = ParsedQuery::parse(query);
    if parsed.is_effectively_empty() {
        return Vec::new();
    }

    let segments = build_segments(target.transcript, options.parallel, options.window);
    if segments.is_empty() {
        return Vec::new();
    }

    let mut candidates = if parsed.is_quoted_only() {
        exact_candidates(&segments, target, &parsed, options)
    } else {
        lexical_candidates(&segments, target, &parsed, options)
    };
    if let Some(lines) = target.lines {
        candidates = show_own_lines(candidates, lines, options.limit, options.parallel);
    }
    sort_candidates(&mut candidates, parsed.is_quoted_only());
    candidates.truncate(options.limit);
    candidates
}

fn lexical_candidates(
    segments: &[Segment],
    target: AgentTranscriptSearchTarget<'_>,
    parsed: &ParsedQuery,
    options: AgentRetrievalOptions,
) -> Vec<Candidate> {
    let unquoted_terms = unquoted_terms(parsed.unquoted());
    let normalized_query = normalize_for_search(
        &unquoted_terms
            .iter()
            .copied()
            .filter(|term| !term.contains('_'))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let query_words = normalized_query
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let identifier_literals = unquoted_terms
        .iter()
        .copied()
        .filter(|term| term.contains('_'))
        .map(|term| Literal::new(term.to_string()));
    let literal_filters = parsed
        .literals()
        .iter()
        .cloned()
        .chain(identifier_literals)
        .collect::<Vec<_>>();

    if query_words.is_empty() && literal_filters.is_empty() {
        return Vec::new();
    }
    if query_words.is_empty() {
        return exact_candidates_for_literals(segments, target, &literal_filters, options);
    }

    filter_map_messages(
        segments_by_message(segments),
        options.parallel,
        |message_segments| {
            let body = join_segment_text(&message_segments);
            if !contains_stop(target, &message_segments)
                && (!message_matches_words(&normalize_for_search(&body), &query_words)
                    || !matches_each_within_one_segment(&message_segments, &literal_filters))
            {
                return None;
            }
            let ranges = collect_match_ranges(&message_segments, &query_words, &literal_filters);
            if ranges.is_empty() {
                return None;
            }
            Some(candidate_from_ranges(CandidateInput {
                target,
                message_ordinal: message_segments[0].message_ordinal,
                body: &body,
                query_words: &query_words,
                literals: &literal_filters,
                ranges,
            }))
        },
    )
}

fn exact_candidates(
    segments: &[Segment],
    target: AgentTranscriptSearchTarget<'_>,
    parsed: &ParsedQuery,
    options: AgentRetrievalOptions,
) -> Vec<Candidate> {
    exact_candidates_for_literals(segments, target, parsed.literals(), options)
}

fn exact_candidates_for_literals(
    segments: &[Segment],
    target: AgentTranscriptSearchTarget<'_>,
    literals: &[Literal],
    options: AgentRetrievalOptions,
) -> Vec<Candidate> {
    if literals.is_empty() {
        return Vec::new();
    }

    filter_map_messages(
        segments_by_message(segments),
        options.parallel,
        |message_segments| {
            if !contains_stop(target, &message_segments)
                && !matches_each_within_one_segment(&message_segments, literals)
            {
                return None;
            }
            let body = join_segment_text(&message_segments);
            let ranges = collect_match_ranges(&message_segments, &[], literals);
            if ranges.is_empty() {
                return None;
            }
            Some(candidate_from_ranges(CandidateInput {
                target,
                message_ordinal: message_segments[0].message_ordinal,
                body: &body,
                query_words: &[],
                literals,
                ranges,
            }))
        },
    )
}

/// True when the message of `message_segments` contains a stop of
/// `target`'s lines: it is a hit whichever terms it contains.
fn contains_stop(target: AgentTranscriptSearchTarget<'_>, message_segments: &[&Segment]) -> bool {
    target
        .lines
        .is_some_and(|lines| lines.contains_stop(message_segments[0].message_ordinal))
}

struct CandidateInput<'a> {
    target: AgentTranscriptSearchTarget<'a>,
    message_ordinal: usize,
    body: &'a str,
    query_words: &'a [String],
    literals: &'a [Literal],
    ranges: Vec<MatchRange>,
}

fn candidate_from_ranges(input: CandidateInput<'_>) -> Candidate {
    let first_start = input
        .ranges
        .iter()
        .map(|range| range.start)
        .min()
        .unwrap_or(0);
    let last_end = input
        .ranges
        .iter()
        .map(|range| range.end)
        .max()
        .unwrap_or(first_start);
    let mut render_options = AgentHitRenderOptions::default();
    for range in &input.ranges {
        render_options.merge(range.render_options);
    }
    let source = input
        .ranges
        .iter()
        .min_by_key(|range| source_rank(range.source))
        .map(|range| range.source)
        .unwrap_or(AgentHitSource::Dialogue);
    let hit_range = MessageRange::single(input.message_ordinal);
    let unique_terms = input
        .ranges
        .iter()
        .map(|range| range.term_index)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let adjacency = adjacency_score(input.body, input.query_words);
    let span = last_end.saturating_sub(first_start).max(1);
    let score = (unique_terms as f64 * 4.0)
        + (input.literals.len() as f64 * 3.0)
        + (adjacency as f64 * 2.0)
        + (1.0 / span as f64);

    let mut hit = AgentSearchHit {
        conversation_ref: input.target.conversation_ref.map(str::to_string),
        score,
        source,
        preview: preview(input.body, first_start, last_end),
        hit_range,
        render_options,
        line: None,
    };
    if let Some(lines) = input.target.lines
        && let Some(line) = lines.stop_line_of(input.message_ordinal)
    {
        hit.show_line(&line, lines.term_count());
    }
    Candidate {
        hit,
        timestamp: input.target.timestamp,
        message_ordinal: input.message_ordinal,
        first_offset: first_start,
    }
}

/// Gives each of `candidates` without a stop its message's own line from
/// `lines`, unless the candidates with a stop fill `limit`: an own line
/// sorts after every stop, so the limit would drop it.
fn show_own_lines(
    candidates: Vec<Candidate>,
    lines: &HitLines,
    limit: usize,
    parallel: ParallelThreshold,
) -> Vec<Candidate> {
    if candidates
        .iter()
        .filter(|candidate| candidate.hit.line.is_some())
        .count()
        >= limit
    {
        return candidates;
    }
    filter_map_messages(candidates, parallel, |mut candidate| {
        if candidate.hit.line.is_none()
            && let Some(line) = lines.own_line_of(candidate.message_ordinal)
        {
            candidate.hit.show_line(&line, lines.term_count());
        }
        Some(candidate)
    })
}

fn build_segments(
    transcript: &AgentTranscript,
    parallel: ParallelThreshold,
    window: TimeFilter,
) -> Vec<Segment> {
    let messages = &transcript.messages;
    let segments = |message| message_segments(message, window);
    if parallel.runs_in_parallel(messages.len()) {
        messages
            .par_iter()
            .with_min_len(MESSAGES_PER_TASK)
            .flat_map_iter(segments)
            .collect()
    } else {
        messages.iter().flat_map(segments).collect()
    }
}

/// The text of every segment retrieval searches in `transcript` within
/// `window`.
#[cfg(test)]
pub(crate) fn segment_texts(transcript: &AgentTranscript, window: TimeFilter) -> Vec<String> {
    build_segments(transcript, ParallelThreshold::DEFAULT, window)
        .into_iter()
        .map(|segment| segment.text)
        .collect()
}

fn message_segments(message: &AgentMessage, window: TimeFilter) -> Vec<Segment> {
    let visibility = ContentVisibility::SEARCH;
    if !visibility.message_is_visible(message)
        || !window.contains_message(TimeSpan::of_message(message))
    {
        return Vec::new();
    }
    message
        .parts
        .iter()
        .filter(|part| visibility.part_is_visible(part))
        .filter_map(|part| segment_for_part(message, part))
        .collect()
}

fn segment_for_part(message: &AgentMessage, part: &AgentMessagePart) -> Option<Segment> {
    let (source, render_options) = match part {
        AgentMessagePart::Text { .. } => (
            AgentHitSource::Dialogue,
            AgentHitRenderOptions {
                subagents: message.parent_tool_use_id.is_some(),
                ..AgentHitRenderOptions::default()
            },
        ),
        AgentMessagePart::ToolUse { .. } => (
            AgentHitSource::Tool,
            AgentHitRenderOptions {
                tools: true,
                subagents: message.parent_tool_use_id.is_some(),
                ..AgentHitRenderOptions::default()
            },
        ),
        AgentMessagePart::ToolResult { .. } => (
            AgentHitSource::Tool,
            AgentHitRenderOptions {
                tool_results: true,
                subagents: message.parent_tool_use_id.is_some(),
                ..AgentHitRenderOptions::default()
            },
        ),
        AgentMessagePart::Thinking { .. } => (
            AgentHitSource::Thinking,
            AgentHitRenderOptions {
                thinking: true,
                subagents: message.parent_tool_use_id.is_some(),
                ..AgentHitRenderOptions::default()
            },
        ),
    };
    Some(Segment {
        message_ordinal: message.ordinal,
        source,
        render_options,
        text: agent_part_text(part)?,
    })
}

fn segments_by_message(segments: &[Segment]) -> Vec<Vec<&Segment>> {
    let mut groups = Vec::new();
    for segment in segments {
        if groups
            .last()
            .and_then(|group: &Vec<&Segment>| group.first().copied())
            .is_some_and(|first| first.message_ordinal == segment.message_ordinal)
        {
            groups
                .last_mut()
                .expect("group exists after last check")
                .push(segment);
        } else {
            groups.push(vec![segment]);
        }
    }
    groups
}

/// True when each of `literals` matches inside one segment. Quoted text does
/// not match across two parts of a message.
fn matches_each_within_one_segment(segments: &[&Segment], literals: &[Literal]) -> bool {
    literals.iter().all(|literal| {
        segments
            .iter()
            .any(|segment| literal.matches(&segment.text))
    })
}

fn join_segment_text(segments: &[&Segment]) -> String {
    segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn unquoted_terms(unquoted: &str) -> Vec<&str> {
    unquoted.split_whitespace().collect()
}

fn message_matches_words(normalized: &str, words: &[String]) -> bool {
    words.iter().all(|word| {
        contains_prefix_match(normalized, word) || (contains_cjk(word) && normalized.contains(word))
    })
}

fn collect_match_ranges(
    segments: &[&Segment],
    query_words: &[String],
    literals: &[Literal],
) -> Vec<MatchRange> {
    let mut ranges = Vec::new();
    let mut body_offset = 0usize;
    for segment in segments {
        if !query_words.is_empty() {
            let normalized = normalize_for_search(&segment.text);
            for (term_index, word) in query_words.iter().enumerate() {
                if normalized_word_matches(&normalized, word) {
                    ranges.push(MatchRange {
                        start: body_offset,
                        end: body_offset + segment.text.len(),
                        term_index,
                        source: segment.source,
                        render_options: segment.render_options,
                    });
                }
            }
        }
        let literal_offset = query_words.len();
        for (literal_index, literal) in literals.iter().enumerate() {
            for (start, end) in literal.match_ranges(&segment.text) {
                ranges.push(MatchRange {
                    start: body_offset + start,
                    end: body_offset + end,
                    term_index: literal_offset + literal_index,
                    source: segment.source,
                    render_options: segment.render_options,
                });
            }
        }
        body_offset += segment.text.len() + 1;
    }
    ranges.sort_unstable_by_key(|range| (range.start, range.end, range.term_index));
    ranges
}

fn normalized_word_matches(normalized_text: &str, word: &str) -> bool {
    contains_prefix_match(normalized_text, word)
        || (contains_cjk(word) && normalized_text.contains(word))
}

fn adjacency_score(body: &str, query_words: &[String]) -> usize {
    if query_words.len() < 2 {
        return 0;
    }
    let normalized = normalize_for_search(body);
    query_words
        .windows(2)
        .filter(|pair| normalized.contains(&format!("{} {}", pair[0], pair[1])))
        .count()
}

fn preview(body: &str, start: usize, end: usize) -> String {
    let safe_start = floor_char_boundary(body, start);
    let safe_end = ceil_char_boundary(body, end).max(safe_start);
    let prefix_start = body[..safe_start]
        .char_indices()
        .rev()
        .nth(40)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let suffix_end = body[safe_end..]
        .char_indices()
        .nth(80)
        .map(|(idx, _)| safe_end + idx)
        .unwrap_or(body.len());
    format_evidence_preview(&body[prefix_start..suffix_end])
}

/// The preview of a hit's line: the line from [`CHARS_BEFORE_TERM`] before
/// its first term, after the first line of the tool call it is in, within
/// [`MAX_PREVIEW_CHARS`].
fn line_preview(line: &HitLine) -> String {
    let before = line.text[..line.first_term]
        .char_indices()
        .rev()
        .nth(CHARS_BEFORE_TERM - 1)
        .map_or(0, |(index, _)| index);
    let shown = format_evidence_preview(&line.text[before..]);
    match &line.call {
        Some(call) => preview_after_call(&shown, call),
        None => shown,
    }
}

/// `preview` after the tool call's first line `call`, within
/// [`MAX_PREVIEW_CHARS`].
pub(crate) fn preview_after_call(preview: &str, call: &str) -> String {
    truncate_chars(
        &format!("{} · {preview}", call_line(call)),
        MAX_PREVIEW_CHARS,
    )
}

/// A tool call's first line within [`CALL_LINE_CHARS`]: the tool's name,
/// then the end of the rest, truncated from the left at a path separator so
/// the file name stays.
fn call_line(call: &str) -> String {
    let normalized = sanitize_agent_text(call)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.chars().count() <= CALL_LINE_CHARS {
        return normalized;
    }
    let (tool, rest) = match normalized.split_once(": ") {
        Some((tool, rest)) => (format!("{tool}: "), rest),
        None => (String::new(), normalized.as_str()),
    };
    let kept = CALL_LINE_CHARS.saturating_sub(tool.chars().count() + 1);
    let tail_start = rest
        .char_indices()
        .rev()
        .nth(kept.saturating_sub(1))
        .map_or(0, |(index, _)| index);
    let tail = &rest[tail_start..];
    let tail = tail
        .find(['/', '\\'])
        .map_or(tail, |separator| &tail[separator..]);
    format!("{tool}…{tail}")
}

pub(crate) fn format_evidence_preview(text: &str) -> String {
    let sanitized = sanitize_agent_text(text);
    let normalized = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&normalized, MAX_PREVIEW_CHARS)
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Sorts a session's candidates by their lines' order
/// ([`LineFacts::order_of`]), then dialogue first when `prefer_dialogue`,
/// then by score, time and place.
fn sort_candidates(candidates: &mut [Candidate], prefer_dialogue: bool) {
    candidates.sort_by(|a, b| {
        let source_order = if prefer_dialogue {
            source_rank(a.hit.source).cmp(&source_rank(b.hit.source))
        } else {
            Ordering::Equal
        };
        LineFacts::order_of(a.hit.line)
            .cmp(&LineFacts::order_of(b.hit.line))
            .then(source_order)
            .then_with(|| {
                b.hit
                    .score
                    .partial_cmp(&a.hit.score)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| a.hit.conversation_ref.cmp(&b.hit.conversation_ref))
            .then_with(|| a.message_ordinal.cmp(&b.message_ordinal))
            .then_with(|| source_rank(a.hit.source).cmp(&source_rank(b.hit.source)))
            .then_with(|| a.first_offset.cmp(&b.first_offset))
    });
}

fn source_rank(source: AgentHitSource) -> u8 {
    match source {
        AgentHitSource::Dialogue => 0,
        AgentHitSource::Tool => 1,
        AgentHitSource::Thinking => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::test_support::{source, text_message};
    use crate::agent::transcript::{AgentMessageRole, AgentTranscript};
    use chrono::{Duration, TimeZone};
    use serde_json::{Value, json};

    fn tool_result_message(ordinal: usize, content: Value) -> AgentMessage {
        AgentMessage {
            parts: vec![AgentMessagePart::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: Some(content),
                source: source(AgentMessageRole::User),
            }],
            ..text_message(ordinal, AgentMessageRole::User, "")
        }
    }

    fn transcript(messages: Vec<AgentMessage>) -> AgentTranscript {
        crate::agent::test_support::transcript(messages, "session.jsonl")
    }

    fn options() -> AgentRetrievalOptions {
        AgentRetrievalOptions::default()
    }

    #[test]
    fn evidence_preview_formatting_is_unicode_bounded_and_sanitized() {
        let text = format!("  alpha\n\u{1b}[31m{} tail  ", "🙂 ".repeat(200));

        let preview = format_evidence_preview(&text);

        assert_eq!(preview.chars().count(), MAX_PREVIEW_CHARS);
        assert!(preview.starts_with("alpha 🙂"));
        assert!(!preview.contains('\u{1b}'));
        assert!(!preview.contains('\n'));
    }

    #[test]
    fn exact_tool_result_query_returns_tool_hit_on_readable_message() {
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "question"),
            tool_result_message(2, json!("hidden_exact_tool_needle")),
        ]);

        let hits = retrieve_agent_hits(&transcript, "\"hidden_exact_tool_needle\"", options());

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, AgentHitSource::Tool);
        assert!(hits[0].render_options.tool_results);
        assert_eq!(hits[0].hit_range, MessageRange::single(2));
        assert!(hits[0].preview.contains("hidden_exact_tool_needle"));
    }

    #[test]
    fn lexical_terms_cluster_to_tight_hit_range() {
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "alpha only"),
            text_message(2, AgentMessageRole::Assistant, "near alpha beta evidence"),
            text_message(3, AgentMessageRole::User, "beta only"),
        ]);

        let hits = retrieve_agent_hits(&transcript, "alpha beta", options());

        assert_eq!(hits[0].hit_range, MessageRange::single(2));
        assert_ne!(hits[0].hit_range, MessageRange { start: 1, end: 3 });
    }

    #[test]
    fn mixed_query_requires_unquoted_terms_and_literals_in_same_message() {
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "alpha beta beta beta"),
            text_message(
                2,
                AgentMessageRole::Assistant,
                "alpha beta with exact_literal nearby",
            ),
        ]);

        let hits = retrieve_agent_hits(&transcript, "alpha beta \"exact_literal\"", options());

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].hit_range, MessageRange::single(2));
        assert!(hits[0].preview.contains("exact_literal"));
    }

    #[test]
    fn split_literal_and_lexical_terms_do_not_match_across_messages() {
        let transcript = transcript(vec![
            text_message(1, AgentMessageRole::User, "alpha beta"),
            text_message(2, AgentMessageRole::Assistant, "exact_literal"),
        ]);

        let hits = retrieve_agent_hits(&transcript, "alpha beta \"exact_literal\"", options());

        assert!(hits.is_empty());
    }

    #[test]
    fn long_transcript_gives_same_hits_on_rayon_pool_as_on_one_thread() {
        let messages = (1..=400)
            .map(|ordinal| {
                let (role, text) = match ordinal % 7 {
                    0 => (AgentMessageRole::Assistant, "alpha beta needle_phrase here"),
                    3 => (AgentMessageRole::User, "alpha then later beta"),
                    _ => (AgentMessageRole::User, "nothing relevant"),
                };
                text_message(ordinal, role, text)
            })
            .collect();
        let transcript = transcript(messages);
        let hits = |query: &str, parallel| {
            retrieve_agent_hits(
                &transcript,
                query,
                AgentRetrievalOptions {
                    limit: 1_000,
                    parallel,
                    ..options()
                },
            )
        };

        for query in ["alpha beta", "\"needle_phrase\""] {
            let on_the_pool = hits(query, ParallelThreshold::ALWAYS);
            assert!(on_the_pool.len() > 50, "{query}");
            assert_eq!(
                on_the_pool,
                hits(query, ParallelThreshold::NEVER),
                "{query}"
            );
        }
    }

    #[test]
    fn empty_results_are_deterministic() {
        let transcript = transcript(vec![text_message(1, AgentMessageRole::User, "alpha")]);

        let first = retrieve_agent_hits(&transcript, "missing", options());
        let second = retrieve_agent_hits(&transcript, "missing", options());

        assert!(first.is_empty());
        assert_eq!(first, second);
    }

    #[test]
    fn exact_hits_across_targets_are_newest_first_with_tie_breakers() {
        let older = transcript(vec![text_message(1, AgentMessageRole::User, "needle")]);
        let newer = transcript(vec![text_message(1, AgentMessageRole::User, "needle")]);
        let tied_a = transcript(vec![text_message(1, AgentMessageRole::User, "needle")]);
        let tied_b = transcript(vec![text_message(1, AgentMessageRole::User, "needle")]);
        let now = Local.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap();
        let tied_time = now - Duration::hours(2);

        let hits = retrieve_agent_hits_for_targets(
            &[
                AgentTranscriptSearchTarget::whole(
                    &older,
                    Some("ch_old"),
                    Some(now - Duration::days(1)),
                ),
                AgentTranscriptSearchTarget::whole(&newer, Some("ch_new"), Some(now)),
                AgentTranscriptSearchTarget::whole(&tied_b, Some("ch_b"), Some(tied_time)),
                AgentTranscriptSearchTarget::whole(&tied_a, Some("ch_a"), Some(tied_time)),
            ],
            "\"needle\"",
            AgentRetrievalOptions {
                limit: 4,
                ..options()
            },
        );

        assert_eq!(
            hits.iter()
                .map(|hit| hit.conversation_ref.as_deref().unwrap())
                .collect::<Vec<_>>(),
            vec!["ch_new", "ch_a", "ch_b", "ch_old"]
        );
    }

    #[test]
    fn direct_exact_matches_rank_above_newer_tool_results() {
        let direct = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            "protocol versioning",
        )]);
        let tool = transcript(vec![tool_result_message(1, json!("protocol versioning"))]);
        let now = Local.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap();

        let hits = retrieve_agent_hits_for_targets(
            &[
                AgentTranscriptSearchTarget::whole(&tool, Some("ch_tool"), Some(now)),
                AgentTranscriptSearchTarget::whole(
                    &direct,
                    Some("ch_direct"),
                    Some(now - Duration::days(1)),
                ),
            ],
            "\"protocol versioning\"",
            AgentRetrievalOptions {
                limit: 2,
                ..options()
            },
        );

        assert_eq!(hits[0].conversation_ref.as_deref(), Some("ch_direct"));
        assert_eq!(hits[0].source, AgentHitSource::Dialogue);
        assert_eq!(hits[1].conversation_ref.as_deref(), Some("ch_tool"));
        assert_eq!(hits[1].source, AgentHitSource::Tool);
    }

    #[test]
    fn exact_search_finds_phrase_in_middle_of_long_tool_result() {
        let padding = "x ".repeat(crate::agent::transcript::MAX_AGENT_SEGMENT_CHARS);
        let long = format!("HEAD {padding} middle_needle {padding} TAIL");
        let transcript = transcript(vec![tool_result_message(1, json!(long))]);

        for query in ["\"HEAD\"", "\"middle_needle\"", "\"TAIL\""] {
            assert_eq!(retrieve_agent_hits(&transcript, query, options()).len(), 1);
        }
    }

    #[test]
    fn exact_search_finds_phrase_past_16k_in_text_part() {
        let long = format!(
            "{} late_needle",
            "y ".repeat(crate::agent::transcript::MAX_AGENT_SEGMENT_CHARS)
        );
        let transcript = transcript(vec![text_message(1, AgentMessageRole::Assistant, &long)]);

        let hits = retrieve_agent_hits(&transcript, "\"late_needle\"", options());

        assert_eq!(hits.len(), 1);
        assert!(hits[0].preview.contains("late_needle"));
    }

    #[test]
    fn exact_search_matches_phrase_across_line_break() {
        let transcript = transcript(vec![text_message(
            1,
            AgentMessageRole::Assistant,
            "retry\n\n  backoff",
        )]);

        let hits = retrieve_agent_hits(&transcript, "\"retry backoff\"", options());

        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn quoted_text_across_two_parts_of_message_doesnt_give_hit() {
        let text_part = |text: &str| AgentMessagePart::Text {
            text: text.to_string(),
            source: source(AgentMessageRole::Assistant),
        };
        let transcript = transcript(vec![AgentMessage {
            parts: vec![text_part("first half"), text_part("second half")],
            ..text_message(1, AgentMessageRole::Assistant, "")
        }]);

        for query in ["\"half second\"", "first \"half second\""] {
            assert!(
                retrieve_agent_hits(&transcript, query, options()).is_empty(),
                "{query}"
            );
        }
        assert_eq!(
            retrieve_agent_hits(&transcript, "\"first half\"", options()).len(),
            1
        );
    }

    #[test]
    fn lexical_word_ranges_cover_part_holding_word() {
        let transcript = transcript(vec![AgentMessage {
            parts: vec![
                AgentMessagePart::Text {
                    text: "unrelated opening".to_string(),
                    source: source(AgentMessageRole::Assistant),
                },
                AgentMessagePart::Text {
                    text: "set API_KEY now".to_string(),
                    source: source(AgentMessageRole::Assistant),
                },
            ],
            ..text_message(1, AgentMessageRole::Assistant, "")
        }]);

        let hits = retrieve_agent_hits(&transcript, "api key", options());

        assert_eq!(hits.len(), 1);
        assert!(hits[0].preview.contains("API_KEY"));
    }
}
