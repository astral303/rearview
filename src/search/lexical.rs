use crate::agent::refs::MessageRange;
use crate::error::Result;
use crate::history::Conversation;
use crate::history::message_texts::{PADDED_MESSAGE_SEPARATOR, push_separated};
use crate::history::parser::normalize_whitespace;
pub(crate) use crate::history::sqlite_cache::ScanScope;
use crate::search::literal::{Literal, LiteralCorpusEntry, literal_text_of, matches_all_literals};
use crate::search::query::ParsedQuery;
pub use crate::text_match::normalize_for_search;
use crate::time_filter::TimeFilter;
use chrono::{DateTime, Duration, Local, TimeZone};
use rayon::prelude::*;
use std::borrow::{Borrow, Cow};
use std::sync::Arc;

mod chunked;
mod hit_messages;
mod in_memory;
mod origin_counts;
#[cfg(test)]
mod origin_tests;
mod raw;
pub(crate) mod stops;
mod streamed;
#[cfg(test)]
pub(crate) use streamed::hit_messages_of_texts;

pub use hit_messages::{HitMessages, RetrievalTerms, SessionHitMessages};
pub(crate) use in_memory::{
    BatchReply, CopiesToRead, ReadFailure, SessionsWithoutTexts, TextsRead,
};
pub use in_memory::{SearchTextsInMemory, SessionSearchTexts};
use raw::RawQuery;

/// Precomputed search data for a conversation, built for one time window.
#[derive(Clone)]
pub struct SearchableConversation {
    /// The text Stage 1 rejects a session on when a query word is missing
    /// from it: the body, then the project name. Shared, so a copy of the
    /// search data handed to a worker does not copy each session's text.
    pub text_lower: Arc<str>,
    /// Normalized custom_title only (small, typically <100 chars)
    pub title_lower: String,
    /// Normalized summary only (small, typically <500 chars)
    pub summary_lower: String,
    /// Normalized project_name only (small, typically <50 chars)
    pub project_lower: String,
    /// Original conversation index
    pub index: usize,
    /// The length of the body at the start of `text_lower`.
    body_len: usize,
    /// The runs of the session's messages inside the window; `None` without
    /// a window.
    messages_inside_window: Option<Arc<[MessageRange]>>,
    /// The time the session's freshness and ties read: its last activity,
    /// or under a window its last message inside it, or its last activity
    /// when no message is inside it. Activity after `--before` does not raise
    /// its rank.
    ranked_time: DateTime<Local>,
}

impl SearchableConversation {
    /// The normalized body the body field scores against: `text_lower`
    /// without the project name.
    pub fn body_lower(&self) -> &str {
        &self.text_lower[..self.body_len]
    }

    /// The runs of the session's messages inside the window; `None` without
    /// a window.
    pub fn messages_inside_window(&self) -> Option<&Arc<[MessageRange]>> {
        self.messages_inside_window.as_ref()
    }
}

/// The runs of `conversation`'s messages inside `window`; `None` when
/// `window` is not active.
fn messages_inside(
    conversation: &Conversation,
    window: &TimeFilter,
) -> Option<Arc<[MessageRange]>> {
    window
        .is_active()
        .then(|| conversation.message_times.ranges_within(window).into())
}

/// The time `conversation` ranks by under `window`: its last message inside
/// the window, or its last activity without a window or when no message is
/// inside it.
fn ranked_time(conversation: &Conversation, window: &TimeFilter) -> DateTime<Local> {
    if !window.is_active() {
        return conversation.timestamp;
    }
    conversation
        .message_times
        .last_second_within(window)
        .and_then(|second| Local.timestamp_opt(second, 0).single())
        .unwrap_or(conversation.timestamp)
}

/// Check if a query looks like a UUID (e.g., e7d318b1-4274-4ee2-a341-e94893b5df49)
pub fn is_uuid(query: &str) -> bool {
    let q = query.trim();
    if q.len() != 36 {
        return false;
    }
    let parts: Vec<&str> = q.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let expected_lens = [8, 4, 4, 4, 12];
    parts
        .iter()
        .zip(expected_lens.iter())
        .all(|(part, &len)| part.len() == len && part.chars().all(|c| c.is_ascii_hexdigit()))
}

/// True when `query` names the session stored as `stored`. Hex UUIDs match
/// whatever case each is written in; every other shape must match exactly,
/// because OpenCode builds ids from a base62 alphabet where `a` and `A` are
/// two ids.
pub fn session_id_matches(stored: &str, query: &str) -> bool {
    if is_uuid(stored) && is_uuid(query) {
        stored.eq_ignore_ascii_case(query)
    } else {
        stored == query
    }
}

/// The form to probe a file name, directory or index with: a UUID lowercased,
/// every other id as typed.
pub fn session_id_for_lookup(query: &str) -> Cow<'_, str> {
    if is_uuid(query) {
        Cow::Owned(query.to_ascii_lowercase())
    } else {
        Cow::Borrowed(query)
    }
}

/// The search data of each of `conversations`. The parse or the cache load
/// normalised the dialogue; this normalises the sub-agents' text, thinking
/// and tool calls.
pub fn precompute_search_text(conversations: &[Conversation]) -> Vec<SearchableConversation> {
    precompute_search_text_within(conversations, &TimeFilter::default())
}

/// The search data of each of `conversations` for `window`.
pub fn precompute_search_text_within(
    conversations: &[Conversation],
    window: &TimeFilter,
) -> Vec<SearchableConversation> {
    conversations
        .par_iter()
        .enumerate()
        .map(|(index, conversation)| searchable_conversation_within(conversation, index, window))
        .collect()
}

/// `agent search`'s texts for each session, built for one time window, as
/// the list builds its own: with the window active, of its messages inside
/// the window, beside its title, summary and project name.
pub struct AgentSearchTexts {
    searchable: Vec<SearchableConversation>,
    window: TimeFilter,
}

pub fn precompute_agent_search_text(
    conversations: &[Conversation],
    window: &TimeFilter,
) -> AgentSearchTexts {
    AgentSearchTexts {
        searchable: precompute_search_text_within(conversations, window),
        window: *window,
    }
}

fn normalized_field(field: Option<&str>) -> String {
    field.map(normalize_for_search).unwrap_or_default()
}

/// The search data of the conversation at `index` for `window`, as
/// [`precompute_search_text_within`] builds it for each conversation: its
/// body contains the dialogue, then sub-agents' text, thinking and tool
/// calls; with `window` active, of its messages inside the window alone.
pub fn searchable_conversation_within(
    conv: &Conversation,
    index: usize,
    window: &TimeFilter,
) -> SearchableConversation {
    let title_lower = normalized_field(conv.custom_title.as_deref());
    let summary_lower = normalized_field(conv.summary.as_deref());
    let project_lower = normalized_field(conv.project_name.as_deref());
    let messages_inside_window = messages_inside(conv, window);
    let (dialogue_lower, agent_texts) = match &messages_inside_window {
        None => (
            Cow::Borrowed(conv.search_text_lower.as_str()),
            [
                normalize_for_search(&conv.agent_search_text),
                normalize_for_search(&conv.thinking_and_tool_call_text),
            ],
        ),
        Some(messages) => {
            let texts = conv.texts_of(messages);
            (
                Cow::Owned(normalize_for_search(&texts.full_text)),
                [
                    normalize_for_search(&texts.agent_search_text),
                    normalize_for_search(&texts.thinking_and_tool_call_text),
                ],
            )
        }
    };

    // The title and the summary are read with whitespace collapsed, as a
    // search of the session cache's texts reads them. A cached row leaves
    // them out: `streamed::collect_all` counts them with the cache's texts.
    let title_and_summary_lower = if conv.cached_session.is_some() {
        Vec::new()
    } else {
        conv.title_and_summary_texts()
            .map(|text| normalize_for_search(&normalize_whitespace(text)))
            .collect::<Vec<_>>()
    };
    // Stage 1 reads the body and the project name as one text; the body field
    // scores the part before the project name.
    let mut text_lower = String::with_capacity(
        title_and_summary_lower
            .iter()
            .chain(&agent_texts)
            .map(|text| text.len() + PADDED_MESSAGE_SEPARATOR.len())
            .sum::<usize>()
            + dialogue_lower.len()
            + project_lower.len()
            + 1,
    );
    for text in title_and_summary_lower
        .iter()
        .map(String::as_str)
        .chain([dialogue_lower.as_ref()])
    {
        push_separated(&mut text_lower, text);
    }
    for agent_text in &agent_texts {
        push_separated(&mut text_lower, agent_text);
    }
    let body_len = text_lower.len();
    if !project_lower.is_empty() {
        text_lower.push(' ');
        text_lower.push_str(&project_lower);
    }

    SearchableConversation {
        text_lower: Arc::from(text_lower),
        title_lower,
        summary_lower,
        project_lower,
        index,
        body_len,
        messages_inside_window,
        ranked_time: ranked_time(conv, window),
    }
}

/// Filter and score conversations based on query
/// Returns indices into the original conversations vec, sorted by score descending
#[cfg(test)]
pub fn search<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    query: &str,
    now: DateTime<Local>,
) -> Vec<usize> {
    search_with_texts(
        conversations,
        searchable,
        &SearchTextsInMemory::default(),
        query,
        now,
    )
}

/// The session list's search, over the texts `texts` holds and the rows'
/// own fields. It does not read the session cache.
pub fn search_with_texts<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    texts: &SearchTextsInMemory,
    query: &str,
    now: DateTime<Local>,
) -> Vec<usize> {
    search_list(conversations, searchable, texts, query, now)
        .into_iter()
        .map(|result| result.index)
        .collect()
}

/// A result of the session list's search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListResult {
    pub index: usize,
    /// As [`ScoreDebug::line_origin`].
    pub line_origin: Option<crate::search::SearchOrigin>,
    /// As [`ScoreDebug::texts_contain_term`].
    pub texts_contain_term: bool,
}

impl ListResult {
    /// The result of the session at `index`, scored `score`.
    pub fn new(index: usize, score: &ScoreDebug) -> Self {
        Self {
            index,
            line_origin: score.line_origin(),
            texts_contain_term: score.texts_contain_term(),
        }
    }
}

/// [`search_with_texts`], each result with the origin of its line bonus.
pub fn search_list<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    texts: &SearchTextsInMemory,
    query: &str,
    now: DateTime<Local>,
) -> Vec<ListResult> {
    debug_search_with_surface(
        conversations,
        searchable,
        query,
        now,
        SearchSurface::List(texts),
        |_| true,
    )
    .expect("the session list's search reads memory alone")
    .results
    .into_iter()
    .map(|(index, score)| ListResult::new(index, &score))
    .collect()
}

#[cfg(test)]
pub fn agent_search(
    conversations: &[Conversation],
    texts: &AgentSearchTexts,
    query: &str,
    now: DateTime<Local>,
) -> Vec<usize> {
    try_agent_search(
        conversations,
        texts,
        query,
        RetrievalTerms::WordsAndLiterals,
        now,
        |_| true,
        ScanScope::AllWorkspaces,
    )
    .expect("in-memory search")
    .ranked
    .into_iter()
    .map(|session| session.index)
    .collect()
}

/// A conversation matching the query: its index in the conversations, and
/// its score, the total `--debug-search` prints for it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RankedSession {
    pub index: usize,
    pub score: f64,
    /// Which of the session's title, summary and project contain a term.
    pub matched_fields: MatchedFields,
}

/// The session's title, summary and project, the fields the ranking scores
/// beside its texts, each true when it contains a term of the query.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MatchedFields {
    pub title: bool,
    pub summary: bool,
    pub project: bool,
}

impl MatchedFields {
    /// True when none of the fields contains a term.
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// The names of the fields containing a term, in the order the ranking
    /// scores them.
    pub fn names(self) -> Vec<&'static str> {
        [
            (self.title, "title"),
            (self.summary, "summary"),
            (self.project, "project"),
        ]
        .into_iter()
        .filter_map(|(matched, name)| matched.then_some(name))
        .collect()
    }
}

/// `agent search`'s ranking of the conversations a scope keeps.
pub struct AgentRanking {
    /// The conversations matching the query, best first.
    pub ranked: Vec<RankedSession>,
    /// Each cached conversation's messages holding every term `retrieval`
    /// requires.
    pub hit_messages: HitMessages,
    /// The conversations in scope whose session was no longer in the session
    /// cache, or whose cached copy was not ready, during the ranking: neither
    /// ranked nor holding hit messages.
    pub no_longer_cached: Vec<usize>,
    /// The conversations in scope whose read failed during the ranking, each
    /// with its error: neither ranked nor holding hit messages.
    pub failed_reads: Vec<(usize, crate::error::AppError)>,
    terms: CountedTerms,
    window: TimeFilter,
    retrieval: RetrievalTerms,
}

impl AgentRanking {
    /// True when the query doesn't hold a word or a literal, such as a query
    /// of separators: no message holds a hit.
    pub(crate) fn counts_no_terms(&self) -> bool {
        self.terms.words.trim().is_empty() && self.terms.literals.is_empty()
    }

    /// The time window the ranking counted messages inside.
    pub(crate) fn window(&self) -> &TimeFilter {
        &self.window
    }

    /// The terms a hit's line is matched with: the ranking's, or in exact
    /// mode the phrase alone, as retrieval requires it of a hit.
    pub(crate) fn stop_query(&self) -> stops::StopQuery {
        stops::StopQuery::of_terms(match &self.retrieval {
            RetrievalTerms::WordsAndLiterals => CountedTerms {
                words: self.terms.words.clone(),
                literals: self.terms.literals.clone(),
            },
            RetrievalTerms::Phrase(phrase) => CountedTerms {
                words: String::new(),
                literals: phrase.clone(),
            },
        })
    }

    /// The hit messages of `held`, its texts read alone: the copy another
    /// write gave a ranked session after the ranking scan.
    pub(crate) fn hit_messages_in(
        &self,
        held: &crate::history::sqlite_cache::HeldCopy<'_>,
    ) -> Result<SessionHitMessages> {
        let words = self.terms.words();
        streamed::hit_messages_in(
            held,
            &self.window,
            &self.retrieval,
            &RawQuery::new(&words, &[], &self.terms.literals),
        )
    }
}

/// The conversations `scope` keeps that match `query`, best first, and
/// their hit messages under `retrieval`. Only those conversations' texts are
/// read; `scan_scope` is the selection `scope` makes.
pub fn try_agent_search(
    conversations: &[Conversation],
    texts: &AgentSearchTexts,
    query: &str,
    retrieval: RetrievalTerms,
    now: DateTime<Local>,
    scope: impl Fn(usize) -> bool + Sync,
    scan_scope: ScanScope,
) -> Result<AgentRanking> {
    let surface = SearchSurface::Agent {
        window: &texts.window,
        retrieval: &retrieval,
        scope: scan_scope,
    };
    let terms = CountedTerms::of(&ParsedQuery::parse(query), surface);
    let searched = search_debug_with_query(
        conversations,
        &texts.searchable,
        &terms,
        now,
        surface,
        scope,
    )?;
    let mut no_longer_cached = searched.no_longer_cached.into_iter().collect::<Vec<_>>();
    no_longer_cached.sort_unstable();
    Ok(AgentRanking {
        ranked: searched
            .results
            .into_iter()
            .map(|(index, score)| RankedSession {
                index,
                score: score.total,
                matched_fields: terms
                    .matched_fields(&texts.searchable[index], &conversations[index]),
            })
            .collect(),
        hit_messages: searched.hit_messages,
        no_longer_cached,
        failed_reads: searched.failed_reads,
        terms,
        window: texts.window,
        retrieval,
    })
}

/// The texts a search matches.
#[derive(Clone, Copy)]
enum SearchSurface<'w> {
    /// The session list's: the conversation's dialogue, its sub-agents'
    /// text, thinking and tool calls, and its project name, read from memory
    /// for each session whose texts are held there; under the window its
    /// search data was built for, of the messages inside it.
    List(&'w SearchTextsInMemory),
    /// `agent search`'s: the same texts, read from the session cache; with
    /// the window active, of the messages inside it. The scan also finds the
    /// messages holding every term `retrieval` requires. `scope` is the
    /// selection the searched sessions came from.
    Agent {
        window: &'w TimeFilter,
        retrieval: &'w RetrievalTerms,
        scope: ScanScope,
    },
}

impl<'w> SearchSurface<'w> {
    /// `conversation`'s texts held in memory, for the session list's search.
    fn texts_in_memory(self, conversation: &Conversation) -> Option<&'w SessionSearchTexts> {
        match self {
            Self::List(texts) => texts.get(conversation),
            Self::Agent { .. } => None,
        }
    }
}

/// The texts quoted text matches in, of each conversation `searchable`
/// holds, by its index: under a window, of its messages inside it.
fn literal_corpus<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
) -> Vec<LiteralCorpusEntry> {
    searchable
        .par_iter()
        .map(|s| LiteralCorpusEntry {
            index: s.index,
            text: literal_text_of(
                conversations[s.index].borrow(),
                s.messages_inside_window.as_deref(),
            ),
        })
        .collect()
}

pub struct LexicalDebugSearch {
    pub parsed: ParsedQuery,
    pub results: Vec<(usize, ScoreDebug)>,
}

#[cfg(test)]
pub fn debug_search(
    conversations: &[Conversation],
    searchable: &[SearchableConversation],
    query: &str,
    now: DateTime<Local>,
    scope: impl Fn(usize) -> bool + Sync,
) -> LexicalDebugSearch {
    try_debug_search(
        conversations,
        searchable,
        &SearchTextsInMemory::default(),
        query,
        now,
        scope,
    )
    .expect("in-memory search")
}

pub fn try_debug_search(
    conversations: &[Conversation],
    searchable: &[SearchableConversation],
    texts: &SearchTextsInMemory,
    query: &str,
    now: DateTime<Local>,
    scope: impl Fn(usize) -> bool + Sync,
) -> Result<LexicalDebugSearch> {
    debug_search_with_surface(
        conversations,
        searchable,
        query,
        now,
        SearchSurface::List(texts),
        scope,
    )
}

fn debug_search_with_surface<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    query: &str,
    now: DateTime<Local>,
    surface: SearchSurface<'_>,
    scope: impl Fn(usize) -> bool + Sync,
) -> Result<LexicalDebugSearch> {
    let parsed = ParsedQuery::parse(query);
    let terms = CountedTerms::of(&parsed, surface);
    let results =
        search_debug_with_query(conversations, searchable, &terms, now, surface, scope)?.results;
    Ok(LexicalDebugSearch { parsed, results })
}

/// A search's results, best first, with what its count of stored texts
/// found.
struct Searched {
    results: Vec<(usize, ScoreDebug)>,
    hit_messages: HitMessages,
    /// As [`streamed::StoredCounts::no_longer_cached`].
    no_longer_cached: std::collections::HashSet<usize>,
    /// As [`streamed::StoredCounts::failed`].
    failed_reads: Vec<(usize, crate::error::AppError)>,
}

/// Results matching every literal, best first, and on `agent search`'s
/// surface, the hit messages. A row outside the cache scores its freshness
/// alone.
fn exact_debug_results<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    literals: &[Literal],
    now: DateTime<Local>,
    surface: SearchSurface<'_>,
    scope: impl Fn(usize) -> bool + Sync,
) -> Result<Searched> {
    let corpus = literal_corpus(conversations, searchable);
    let query = RawQuery::new(&[], &[], literals);
    let in_scope = searchable
        .iter()
        .map(|s| s.index)
        .filter(|index| scope(*index))
        .collect::<Vec<_>>();
    let stored = streamed::collect_all(
        conversations,
        searchable,
        &cached_among(conversations, &in_scope),
        surface,
        &query,
    )?;
    let scored = in_scope
        .into_par_iter()
        .filter(|index| !stored.leaves_out(*index))
        .filter_map(|index| {
            let time = searchable[index].ranked_time;
            let score = match stored.counts.get(&index) {
                Some(body) => streamed::score_literals(body, literals, time, now),
                None => matches_all_literals(&corpus[index].text, literals)
                    .then(|| freshness_only(time, now)),
            };
            score.map(|score| (index, score, time))
        })
        .collect();
    Ok(Searched {
        results: best_first(scored),
        hit_messages: stored.hit_messages,
        no_longer_cached: stored.no_longer_cached,
        failed_reads: stored.failed,
    })
}

/// `scored` results, each with the time it ranks by, best first: by score,
/// then newest first.
fn best_first(mut scored: Vec<(usize, ScoreDebug, DateTime<Local>)>) -> Vec<(usize, ScoreDebug)> {
    scored.sort_unstable_by(|a, b| {
        b.1.total
            .partial_cmp(&a.1.total)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.2.cmp(&a.2))
    });
    scored
        .into_iter()
        .map(|(index, score, _)| (index, score))
        .collect()
}

/// Those of `indices` whose conversation the session cache holds.
fn cached_among<C: Borrow<Conversation>>(conversations: &[C], indices: &[usize]) -> Vec<usize> {
    indices
        .iter()
        .copied()
        .filter(|index| conversations[*index].borrow().cached_session.is_some())
        .collect()
}

/// Every conversation in scope, in order, scored by its freshness. A row
/// without search data, while the list loads, ranks by its last activity.
fn browse_debug_results<C: Borrow<Conversation>>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    now: DateTime<Local>,
    scope: impl Fn(usize) -> bool + Sync,
) -> Vec<(usize, ScoreDebug)> {
    conversations
        .iter()
        .enumerate()
        .filter(|(index, _)| scope(*index))
        .map(|(index, conversation)| {
            let time = searchable
                .get(index)
                .map_or(conversation.borrow().timestamp, |s| s.ranked_time);
            (index, freshness_only(time, now))
        })
        .collect()
}

fn freshness_only(time: DateTime<Local>, now: DateTime<Local>) -> ScoreDebug {
    let fresh = freshness_bonus(time, now);
    ScoreDebug {
        total: fresh,
        freshness: fresh,
        fields: vec![],
    }
}

fn identifier_literals(query: &str) -> Vec<Literal> {
    query
        .split_whitespace()
        .filter(|term| term.contains('_'))
        .map(|term| Literal::new(term.to_string()))
        .collect()
}

fn normalized_query_words(query: &str) -> String {
    normalize_for_search(
        &query
            .split_whitespace()
            .filter(|term| !term.contains('_'))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// The normalised words and the literals lexical search counts for a query.
struct CountedTerms {
    words: String,
    literals: Vec<Literal>,
}

impl CountedTerms {
    /// The terms of `parsed`: a quoted-only query's literals alone;
    /// otherwise its words, its literals and each word holding `_` as a
    /// literal. In exact mode also each literal of the phrase not already
    /// among them.
    fn of(parsed: &ParsedQuery, surface: SearchSurface<'_>) -> Self {
        let mut terms = Self::of_query(parsed);
        if let SearchSurface::Agent {
            retrieval: RetrievalTerms::Phrase(phrase),
            ..
        } = surface
        {
            for literal in phrase {
                if !terms.literals.contains(literal) {
                    terms.literals.push(literal.clone());
                }
            }
        }
        terms
    }

    /// The terms of `parsed` on the session list's surface.
    fn of_query(parsed: &ParsedQuery) -> Self {
        if parsed.is_quoted_only() {
            return Self {
                words: String::new(),
                literals: parsed.literals().to_vec(),
            };
        }
        let intent = parsed.lexical_text().trim();
        Self {
            words: normalized_query_words(intent),
            literals: parsed
                .literals()
                .iter()
                .cloned()
                .chain(identifier_literals(intent))
                .collect(),
        }
    }

    fn words(&self) -> Vec<&str> {
        self.words.split_whitespace().collect()
    }

    /// The fields of `row`, searched as `searchable`, containing a term: a
    /// word where the ranking's [`WordMatch`] for the query finds it, or a
    /// literal. A literal names its field although the field's score
    /// doesn't count literals.
    fn matched_fields(
        &self,
        searchable: &SearchableConversation,
        row: &Conversation,
    ) -> MatchedFields {
        let words = self.words();
        let word_match = WordMatch::of(&words);
        let contains_term = |normalized: &str, field: Option<&str>| {
            words.iter().any(|word| word_match.finds(normalized, word))
                || field
                    .is_some_and(|field| self.literals.iter().any(|literal| literal.matches(field)))
        };
        MatchedFields {
            title: contains_term(&searchable.title_lower, row.custom_title.as_deref()),
            summary: contains_term(&searchable.summary_lower, row.summary.as_deref()),
            project: contains_term(&searchable.project_lower, row.project_name.as_deref()),
        }
    }
}

/// The results for `terms`, and on `agent search`'s surface, the hit
/// messages of the conversations read from the session cache. A
/// conversation whose session was no longer in the session cache during the
/// search is not a result.
fn search_debug_with_query<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    terms: &CountedTerms,
    now: DateTime<Local>,
    surface: SearchSurface<'_>,
    scope: impl Fn(usize) -> bool + Sync,
) -> Result<Searched> {
    let literal_filters = &terms.literals;
    let query_words = terms.words();
    if query_words.is_empty() {
        if literal_filters.is_empty() {
            let results = browse_debug_results(conversations, searchable, now, &scope);
            let hit_messages = match surface {
                SearchSurface::Agent { .. } => HitMessages::none_of(
                    results
                        .iter()
                        .map(|&(index, _)| (index, conversations[index].borrow())),
                ),
                SearchSurface::List(_) => HitMessages::default(),
            };
            return Ok(Searched {
                results,
                hit_messages,
                no_longer_cached: std::collections::HashSet::new(),
                failed_reads: Vec::new(),
            });
        }
        return exact_debug_results(
            conversations,
            searchable,
            literal_filters,
            now,
            surface,
            scope,
        );
    }

    let corpus = (!literal_filters.is_empty()).then(|| literal_corpus(conversations, searchable));

    let adjacent_pairs: Vec<String> = if query_words.len() > 1 {
        query_words
            .windows(2)
            .map(|w| format!("{} {}", w[0], w[1]))
            .collect()
    } else {
        vec![]
    };
    let raw_query = RawQuery::new(&query_words, &adjacent_pairs, literal_filters);
    let in_scope = searchable
        .iter()
        .map(|s| s.index)
        .filter(|index| scope(*index))
        .collect::<Vec<_>>();
    let stored = streamed::collect_all(
        conversations,
        searchable,
        &cached_among(conversations, &in_scope),
        surface,
        &raw_query,
    )?;

    let scored: Vec<(usize, ScoreDebug, DateTime<Local>)> = searchable
        .par_iter()
        .map(|s| -> Result<_> {
            if !scope(s.index) || stored.leaves_out(s.index) {
                return Ok(None);
            }
            let time = s.ranked_time;
            if let Some(body) = stored.counts.get(&s.index) {
                return Ok(
                    streamed::score(s, body, &query_words, &adjacent_pairs, time, now)
                        .map(|debug| (s.index, debug, time)),
                );
            }
            if corpus
                .as_ref()
                .is_some_and(|corpus| !matches_all_literals(&corpus[s.index].text, literal_filters))
            {
                return Ok(None);
            }
            Ok(
                score_text_debug(s, s.body_lower(), &query_words, &adjacent_pairs, time, now)
                    .map(|debug| (s.index, debug, time)),
            )
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    Ok(Searched {
        results: best_first(scored),
        hit_messages: stored.hit_messages,
        no_longer_cached: stored.no_longer_cached,
        failed_reads: stored.failed,
    })
}

/// Field weights for scoring
const WEIGHT_TITLE: f64 = 5.0;
const WEIGHT_SUMMARY: f64 = 3.0;
const WEIGHT_PROJECT: f64 = 4.0;
const WEIGHT_BODY: f64 = 1.0;
/// The score of each adjacent pair of query words, before its field's
/// weight.
const PAIR_SCORE: f64 = 2.0;

/// Debug breakdown of a search score
pub struct ScoreDebug {
    pub total: f64,
    pub freshness: f64,
    pub fields: Vec<FieldDebug>,
}

impl ScoreDebug {
    /// The origin of the line earning the body's line bonus: the first
    /// origin, by precedence, of a text with a line containing every term.
    /// `None` without such a line. A line's bonus is positive.
    pub fn line_origin(&self) -> Option<crate::search::SearchOrigin> {
        self.fields
            .iter()
            .flat_map(|field| &field.origins)
            .find(|origin| origin.line_bonus > 0.0)
            .map(|origin| origin.origin)
    }

    /// True when the session's texts, its title and summary aside, contain
    /// a term: false for a session matching in its title, summary or
    /// project alone.
    pub fn texts_contain_term(&self) -> bool {
        self.fields.iter().any(|field| field.texts_contain_term)
    }
}

pub struct FieldDebug {
    pub name: &'static str,
    pub weight: f64,
    pub tf_score: f64,
    pub adjacency_score: f64,
    /// The body's bonus for a line containing every query term, weighted by
    /// the line's origin; 0 for any other field.
    pub line_bonus: f64,
    /// Per query word, or per literal of a query without words: (term,
    /// tf_count, ln_score). For a cached session's body, the count summed
    /// over origins and the score weighted by each origin.
    pub word_details: Vec<(String, usize, f64)>,
    /// A cached session's body score from the texts of each origin, in
    /// [`SearchOrigin::ALL`] order; empty for any other field, and for the
    /// body of a row outside the cache.
    pub origins: Vec<OriginDebug>,
    /// True when the session's texts, its title and summary aside, contain
    /// a term; false for any other field.
    pub texts_contain_term: bool,
}

/// A body's score from the texts of one origin: its term and adjacency
/// scores by the origin's weight, and the line bonus when a line of this
/// origin earned it.
pub struct OriginDebug {
    pub origin: crate::search::SearchOrigin,
    pub tf_score: f64,
    pub adjacency_score: f64,
    pub line_bonus: f64,
    /// Per term, as [`FieldDebug::word_details`], before the weight.
    pub word_details: Vec<(String, usize, f64)>,
}

impl OriginDebug {
    /// True when a term or an adjacent pair was found in this origin's texts.
    pub fn has_count(&self) -> bool {
        self.adjacency_score > 0.0 || self.word_details.iter().any(|(_, count, _)| *count > 0)
    }
}

/// Core scoring implementation used by both score_text and score_text_debug.
///
/// Stage 1: Fast rejection using combined text (AND logic, prefix matching).
/// Stage 2: Per-field scoring with log-saturated TF, adjacency bonuses, field weights.
/// Returns None if Stage 1 rejects the conversation.
fn score_impl(
    s: &SearchableConversation,
    body_lower: &str,
    query_words: &[&str],
    adjacent_pairs: &[String],
    timestamp: DateTime<Local>,
    now: DateTime<Local>,
) -> Option<ScoreDebug> {
    if query_words.is_empty() {
        return None;
    }

    // Stage 1: Fast rejection — all query words must exist as substrings
    for &qw in query_words {
        if !s.text_lower.contains(qw) {
            return None;
        }
    }

    // Stage 1: Prefix matching on combined text (AND logic).
    // If any word has 0 prefix matches in text_lower, reject.
    for &qw in query_words {
        if !WordMatch::WordStart.finds(&s.text_lower, qw) {
            if WordMatch::of(query_words) == WordMatch::Anywhere {
                let fresh = freshness_bonus(timestamp, now);
                let flat = (query_words.len() as f64) * 0.5;
                return Some(ScoreDebug {
                    total: flat + fresh,
                    freshness: fresh,
                    fields: vec![],
                });
            }
            return None;
        }
    }

    // Stage 2: Field-aware scoring
    let fields: &[(&str, f64, &'static str)] = &[
        (&s.title_lower, WEIGHT_TITLE, "title"),
        (&s.summary_lower, WEIGHT_SUMMARY, "summary"),
        (&s.project_lower, WEIGHT_PROJECT, "project"),
        (body_lower, WEIGHT_BODY, "body"),
    ];

    let mut base_score = 0.0;
    let mut field_debugs = Vec::new();

    for &(field, weight, name) in fields {
        if field.is_empty() {
            continue;
        }

        // Per-word log-saturated TF
        let mut field_tf_score = 0.0;
        let mut word_details = Vec::new();
        for &qw in query_words {
            let tf = count_prefix_matches(field, qw, 10); // cap at 10
            let ln_score = if tf > 0 { ((1 + tf) as f64).ln() } else { 0.0 };
            field_tf_score += ln_score;
            word_details.push((qw.to_string(), tf, ln_score));
        }
        let weighted_tf = weight * field_tf_score;
        base_score += weighted_tf;

        // Adjacency bonus using precomputed pairs
        let adj_count = if !adjacent_pairs.is_empty() {
            count_adjacent_pairs(field, adjacent_pairs, 3)
        } else {
            0
        };
        let weighted_adj = weight * PAIR_SCORE * adj_count as f64;
        base_score += weighted_adj;

        let texts_contain_term = name == "body" && field_tf_score > 0.0;
        field_debugs.push(FieldDebug {
            name,
            weight,
            tf_score: weighted_tf,
            adjacency_score: weighted_adj,
            line_bonus: 0.0,
            word_details,
            origins: Vec::new(),
            texts_contain_term,
        });
    }

    let fresh = freshness_bonus(timestamp, now);

    Some(ScoreDebug {
        total: base_score + fresh,
        freshness: fresh,
        fields: field_debugs,
    })
}

/// Score with full debug breakdown. Returns None if Stage 1 rejects.
pub fn score_text_debug(
    s: &SearchableConversation,
    body_lower: &str,
    query_words: &[&str],
    adjacent_pairs: &[String],
    timestamp: DateTime<Local>,
    now: DateTime<Local>,
) -> Option<ScoreDebug> {
    score_impl(s, body_lower, query_words, adjacent_pairs, timestamp, now)
}

/// Returns true if `pos` in `text` is at the start of a word (i.e. preceded by
/// a non-alphanumeric character or is the start of the string). This treats
/// markdown punctuation (`*`, `(`, `:`, `.`, etc.) as word boundaries, so a
/// phrase like `**media pipeline**` is matched the same as `media pipeline`.
fn is_word_start(text: &str, pos: usize) -> bool {
    pos == 0
        || text[..pos]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_alphanumeric())
}

/// Where a query word matches a text for the ranking.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WordMatch {
    /// Where a word of the text starts.
    WordStart,
    /// Anywhere: a query with a CJK word matches each word as a substring
    /// when one doesn't start a word.
    Anywhere,
}

impl WordMatch {
    /// The widest match the ranking accepts for `words`.
    pub(super) fn of(words: &[&str]) -> Self {
        if words.iter().any(|word| {
            word.chars()
                .any(|ch| ('\u{4E00}'..='\u{9FFF}').contains(&ch))
        }) {
            Self::Anywhere
        } else {
            Self::WordStart
        }
    }

    /// True when `text` contains `word` where this match accepts it.
    pub(super) fn finds(self, text: &str, word: &str) -> bool {
        count_prefix_matches(text, word, 1) > 0 || (self == Self::Anywhere && text.contains(word))
    }
}

/// Count prefix matches of `word` in `text`, up to `max_count`.
fn count_prefix_matches(text: &str, word: &str, max_count: usize) -> usize {
    let mut start = 0;
    let mut count = 0;
    while let Some(pos) = text[start..].find(word) {
        let actual_pos = start + pos;
        if is_word_start(text, actual_pos) {
            count += 1;
            if count >= max_count {
                break;
            }
        }
        start = actual_pos + word.len().max(1);
    }
    count
}

/// Count how many precomputed adjacent pairs appear in text.
/// Returns count capped at `max_count`.
fn count_adjacent_pairs(text: &str, adjacent_pairs: &[String], max_count: usize) -> usize {
    let mut count = 0;
    for combined in adjacent_pairs {
        let mut start = 0;
        while let Some(pos) = text[start..].find(combined.as_str()) {
            let actual_pos = start + pos;
            if is_word_start(text, actual_pos) {
                count += 1;
                if count >= max_count {
                    return count;
                }
            }
            start = actual_pos + combined.len().max(1);
        }
    }
    count
}

/// Additive freshness bonus with continuous exponential decay.
/// Max bonus: 2.0 (brand new), half-life: 7 days.
fn freshness_bonus(timestamp: DateTime<Local>, now: DateTime<Local>) -> f64 {
    let age = now.signed_duration_since(timestamp);
    if age < Duration::zero() {
        return 2.0; // future timestamp edge case
    }
    let age_days = age.num_seconds() as f64 / 86_400.0;
    2.0 * 2_f64.powf(-age_days / 7.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;
    use crate::search::test_fixtures::{
        october, one_message_conversation, timed_messages_conversation, window_on_october_10,
        with_agent_texts,
    };

    /// Create a test conversation with optional metadata.
    /// Rebuilds search_text_lower to match production behavior:
    /// custom_title + summary are prepended to body text before normalization.
    fn make_conv_full(
        text: &str,
        project: Option<&str>,
        title: Option<&str>,
        summary: Option<&str>,
        timestamp: DateTime<Local>,
    ) -> Conversation {
        one_message_conversation(text, timestamp, summary, title, project)
    }

    fn make_conv(text: &str, timestamp: DateTime<Local>) -> Conversation {
        make_conv_full(text, None, None, None, timestamp)
    }

    fn make_conv_with_project(
        text: &str,
        project: &str,
        timestamp: DateTime<Local>,
    ) -> Conversation {
        make_conv_full(text, Some(project), None, None, timestamp)
    }

    #[test]
    fn empty_quoted_query_browses_results() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv("older text", now),
            make_conv("newer text", now - Duration::days(1)),
        ];
        let searchable = precompute_search_text(&convs);

        let results = search(&convs, &searchable, "\"\"", now);

        assert_eq!(results, vec![0, 1]);
    }

    #[test]
    fn quoted_identifier_matches_exact_literal_only() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv("literal RESTAURANT_SIGNALS identifier", now),
            make_conv("restaurant signals normalized words only", now),
        ];
        let searchable = precompute_search_text(&convs);

        let results = search(&convs, &searchable, "\"RESTAURANT_SIGNALS\"", now);

        assert_eq!(results, vec![0]);
    }

    #[test]
    fn mixed_query_scores_unquoted_intent_and_requires_literal() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv_full(
                "alpha alpha alpha RESTAURANT_SIGNALS",
                None,
                None,
                None,
                now - Duration::hours(2),
            ),
            make_conv_full("alpha alpha alpha alpha alpha", None, None, None, now),
            make_conv_full("beta RESTAURANT_SIGNALS", None, None, None, now),
        ];
        let searchable = precompute_search_text(&convs);

        let results = search(&convs, &searchable, "alpha \"RESTAURANT_SIGNALS\"", now);

        assert_eq!(results, vec![0]);
    }

    #[test]
    fn quoted_only_query_uses_exact_fallback_newest_first() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv_full("needle_literal", None, None, None, now - Duration::days(1)),
            make_conv_full("needle_literal", None, None, None, now),
            make_conv_full("needle literal", None, None, None, now - Duration::hours(1)),
        ];
        let searchable = precompute_search_text(&convs);

        let results = search(&convs, &searchable, "\"needle_literal\"", now);

        assert_eq!(results, vec![1, 0]);
    }

    #[test]
    fn quoted_phrase_with_run_of_spaces_matches_and_highlights_in_list() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv("deploy, then retry backoff window", now),
            make_conv("retrybackoff written without a space", now),
        ];
        let searchable = precompute_search_text(&convs);
        let query = "\"retry   backoff\"";

        assert_eq!(search(&convs, &searchable, query, now), vec![0]);
        let preview = "retry\t\tbackoff";
        assert_eq!(
            crate::search::preview::HighlightQuery::parse(query).match_ranges(preview),
            vec![(0, preview.len())]
        );
    }

    #[test]
    fn quoted_literals_use_smart_case_in_lexical_search() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv("RESTAURANT_SIGNALS uppercase", now - Duration::hours(1)),
            make_conv("restaurant_signals lowercase", now),
        ];
        let searchable = precompute_search_text(&convs);

        let insensitive = search(&convs, &searchable, "\"restaurant_signals\"", now);
        let sensitive = search(&convs, &searchable, "\"RESTAURANT_SIGNALS\"", now);

        assert_eq!(insensitive, vec![1, 0]);
        assert_eq!(sensitive, vec![0]);
    }

    #[test]
    fn unquoted_identifier_requires_exact_underscore_match() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv("restaurant signals normalized words only", now),
            make_conv("restaurant_signals identifier", now - Duration::hours(1)),
            make_conv(
                "restaurant API_SIGNALS mixed identifier",
                now - Duration::hours(2),
            ),
        ];
        let searchable = precompute_search_text(&convs);

        let results = search(&convs, &searchable, "restaurant_signals", now);

        assert_eq!(results, vec![1]);
    }

    #[test]
    fn debug_search_enforces_literal_filters() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv("alpha RESTAURANT_SIGNALS", now),
            make_conv("alpha restaurant signals", now),
        ];
        let searchable = precompute_search_text(&convs);

        let debug = debug_search(
            &convs,
            &searchable,
            "alpha \"RESTAURANT_SIGNALS\"",
            now,
            |_| true,
        );

        assert_eq!(
            debug
                .results
                .iter()
                .map(|(idx, _)| *idx)
                .collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(debug.parsed.unquoted(), "alpha");
        assert_eq!(debug.parsed.literals()[0].text(), "RESTAURANT_SIGNALS");
    }

    #[test]
    fn search_matches_underscore_separated() {
        let now = TestClock::start_local();
        let convs = vec![make_conv("HARDENED_RUNTIME config", now)];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "harden runtime", now);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_matches_different_case() {
        let now = TestClock::start_local();
        let convs = vec![make_conv("Hardened Runtime enabled", now)];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "harden runtime", now);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_prefix_matches_words() {
        let now = TestClock::start_local();
        let convs = vec![make_conv("hardened security", now)];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "harden", now);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_requires_all_words() {
        let now = TestClock::start_local();
        let convs = vec![make_conv("hardened security", now)];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "harden runtime", now);
        assert_eq!(results.len(), 0); // "runtime" not present
    }

    #[test]
    fn search_with_underscore_in_query_requires_whole_identifier() {
        let now = TestClock::start_local();
        let convs = vec![
            make_conv("hardened runtime enabled", now),
            make_conv("hardened_runtime enabled", now - Duration::hours(1)),
            make_conv("hardened other_runtime enabled", now - Duration::hours(2)),
        ];
        let searchable = precompute_search_text(&convs);

        let results = search(&convs, &searchable, "hardened_runtime", now);

        assert_eq!(results, vec![1]);
    }

    #[test]
    fn freshness_decays_over_time() {
        let now = TestClock::start_local();
        let fresh = freshness_bonus(now - Duration::hours(1), now);
        let week_old = freshness_bonus(now - Duration::days(7), now);
        let month_old = freshness_bonus(now - Duration::days(30), now);
        assert!(fresh > week_old, "fresh should score higher than week-old");
        assert!(
            week_old > month_old,
            "week-old should score higher than month-old"
        );
        assert!(fresh <= 2.0, "freshness bonus should not exceed 2.0");
        assert!(
            month_old > 0.0,
            "old conversations should still get some bonus"
        );
    }

    #[test]
    fn future_timestamp_gets_max_freshness() {
        let now = TestClock::start_local();
        let timestamp = now + Duration::hours(1);
        assert_eq!(freshness_bonus(timestamp, now), 2.0);
    }

    #[test]
    fn continuous_freshness_no_cliff() {
        let now = TestClock::start_local();
        let score_23h = freshness_bonus(now - Duration::hours(23), now);
        let score_25h = freshness_bonus(now - Duration::hours(25), now);
        let diff = (score_23h - score_25h).abs();
        assert!(
            diff < 0.1,
            "no dramatic cliff at 24h boundary: 23h={:.3} 25h={:.3}",
            score_23h,
            score_25h
        );
    }

    #[test]
    fn search_matches_project_name() {
        let now = TestClock::start_local();
        let convs = vec![make_conv_with_project(
            "some conversation",
            "workmux/main-worktree-fix",
            now,
        )];
        let searchable = precompute_search_text(&convs);

        // Match worktree name
        let results = search(&convs, &searchable, "main-worktree-fix", now);
        assert_eq!(results.len(), 1);

        // Match with project prefix
        let results = search(&convs, &searchable, "workmux", now);
        assert_eq!(results.len(), 1);

        // Match project/worktree combined
        let results = search(&convs, &searchable, "workmux main worktree", now);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn project_name_is_lexical_search_metadata_only() {
        let now = TestClock::start_local();
        let convs = vec![make_conv_full(
            "visible dialogue sentinel",
            Some("project lexical sentinel"),
            None,
            None,
            now,
        )];

        let searchable = precompute_search_text(&convs);

        assert!(
            searchable[0]
                .text_lower
                .contains("project lexical sentinel")
        );
        assert_eq!(searchable[0].project_lower, "project lexical sentinel");
        assert!(search(&convs, &searchable, "project lexical", now).contains(&0));
        assert!(
            !convs[0]
                .semantic_turns
                .join(" ")
                .contains("project lexical sentinel")
        );
    }

    #[test]
    fn body_field_holds_agent_text_but_not_project_name() {
        let mut conv = one_message_conversation(
            "visible dialogue",
            TestClock::start_local(),
            None,
            None,
            Some("proj"),
        );
        conv.agent_search_text = "Sub-Agent text".to_string();

        let searchable = precompute_agent_search_text(&[conv], &TimeFilter::default())
            .searchable
            .remove(0);

        assert_eq!(
            searchable.body_lower(),
            "visible dialogue \u{1e} sub agent text"
        );
        assert_eq!(
            &*searchable.text_lower,
            "visible dialogue \u{1e} sub agent text proj"
        );
    }

    /// Asserts that the session list's search and `agent search` each find
    /// `conv`, a row outside the session cache, for each of `queries`.
    fn assert_list_and_agent_search_find(conv: Conversation, queries: &[&str]) {
        let now = TestClock::start_local();
        let convs = vec![conv];
        let list_searchable = precompute_search_text(&convs);
        let agent_searchable = precompute_agent_search_text(&convs, &TimeFilter::default());
        for query in queries {
            assert_eq!(
                search(&convs, &list_searchable, query, now),
                vec![0],
                "the session list's search finds the session for {query}"
            );
            assert_eq!(
                agent_search(&convs, &agent_searchable, query, now),
                vec![0],
                "`agent search` finds the session for {query}"
            );
        }
    }

    #[test]
    fn list_and_agent_search_find_subagent_progress_kept_out_of_full_text() {
        let mut conv = make_conv("visible dialogue", TestClock::start_local());
        conv.agent_search_text = "subagent_progress_needle".to_string();

        assert!(!conv.full_text.contains("subagent_progress_needle"));
        assert_list_and_agent_search_find(
            conv,
            &["subagent_progress_needle", "\"subagent_progress_needle\""],
        );
    }

    #[test]
    fn list_and_agent_search_find_session_matching_only_in_thinking() {
        let mut conv = make_conv("visible dialogue", TestClock::start_local());
        conv.thinking_and_tool_call_text = "weighing the stale index".to_string();

        assert_list_and_agent_search_find(conv, &["stale", "\"stale index\""]);
    }

    #[test]
    fn list_and_agent_search_find_session_matching_only_in_tool_name() {
        let mut conv = make_conv("visible dialogue", TestClock::start_local());
        conv.thinking_and_tool_call_text = "WebFetch: https://example.com".to_string();

        assert_list_and_agent_search_find(conv, &["webfetch", "\"WebFetch\""]);
    }

    /// `convs` in `agent search`'s order for `query` within `window`, once
    /// the session list's search under `window` ranks them in that order.
    fn agent_ranking(convs: &[Conversation], query: &str, window: &TimeFilter) -> Vec<usize> {
        let now = october(10, 23);
        let agent = agent_search(
            convs,
            &precompute_agent_search_text(convs, window),
            query,
            now,
        );
        let list = search(
            convs,
            &precompute_search_text_within(convs, window),
            query,
            now,
        );
        assert_eq!(list, agent, "the list ranks {query:?} as agent search does");
        agent
    }

    #[test]
    fn strong_match_inside_window_ranks_above_old_matches_with_weak_one_inside() {
        let mut old_matches = vec![("the flaky test failed again", october(1, 9)); 10];
        old_matches.push(("one flaky test", october(10, 12)));
        let convs = [
            timed_messages_conversation(&old_matches, None),
            timed_messages_conversation(
                &[
                    ("lunch plans", october(1, 9)),
                    ("the flaky test failed", october(10, 11)),
                    ("the flaky test failed on retry", october(10, 11)),
                    ("the flaky test is fixed", october(10, 12)),
                ],
                None,
            ),
        ];

        assert_eq!(
            agent_ranking(&convs, "flaky test", &TimeFilter::default()),
            [0, 1]
        );
        assert_eq!(
            agent_ranking(&convs, "flaky test", &window_on_october_10()),
            [1, 0]
        );
    }

    #[test]
    fn session_matching_only_outside_window_isnt_ranked_within_it() {
        let convs = [timed_messages_conversation(
            &[
                ("the flaky test failed", october(1, 9)),
                ("lunch plans", october(10, 12)),
            ],
            None,
        )];

        assert_eq!(
            agent_ranking(&convs, "flaky test", &TimeFilter::default()),
            [0]
        );
        assert_eq!(
            agent_ranking(&convs, "flaky test", &window_on_october_10()),
            Vec::<usize>::new()
        );
        assert_eq!(
            agent_ranking(&convs, "\"flaky test\"", &window_on_october_10()),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn quoted_text_inside_window_matches_within_it() {
        let convs = [timed_messages_conversation(
            &[
                ("lunch plans", october(1, 9)),
                ("the flaky test failed", october(10, 12)),
            ],
            None,
        )];

        assert_eq!(
            agent_ranking(&convs, "\"flaky test\"", &window_on_october_10()),
            [0]
        );
    }

    /// A session with one message before the window and one inside it,
    /// neither holding the query word in its `full_text`.
    fn session_across_the_window_start() -> Conversation {
        timed_messages_conversation(
            &[
                ("lunch plans", october(1, 9)),
                ("checking the logs", october(10, 12)),
            ],
            None,
        )
    }

    #[test]
    fn tool_call_inside_window_ranks_its_session() {
        let convs = [
            with_agent_texts(
                session_across_the_window_start(),
                &[],
                &["", "Bash: cargo test --flaky"],
            ),
            with_agent_texts(
                session_across_the_window_start(),
                &[],
                &["Bash: cargo test --flaky", ""],
            ),
        ];

        assert_eq!(
            agent_ranking(&convs, "flaky", &TimeFilter::default()).len(),
            2
        );
        assert_eq!(agent_ranking(&convs, "flaky", &window_on_october_10()), [0]);
    }

    #[test]
    fn subagent_message_inside_window_ranks_its_session() {
        let convs = [
            with_agent_texts(
                session_across_the_window_start(),
                &["", "the flaky test failed"],
                &[],
            ),
            with_agent_texts(
                session_across_the_window_start(),
                &["the flaky test failed", ""],
                &[],
            ),
        ];

        assert_eq!(
            agent_ranking(&convs, "flaky", &TimeFilter::default()).len(),
            2
        );
        assert_eq!(agent_ranking(&convs, "flaky", &window_on_october_10()), [0]);
    }

    #[test]
    fn session_list_doesnt_match_quoted_text_across_two_messages() {
        let convs = [timed_messages_conversation(
            &[
                ("the build was flaky", october(10, 11)),
                ("test runs passed", october(10, 12)),
            ],
            None,
        )];
        let searchable = precompute_search_text(&convs);
        let list_search = |query| search(&convs, &searchable, query, october(10, 23));

        assert_eq!(list_search("flaky test"), [0]);
        assert!(list_search("\"flaky test\"").is_empty());
    }

    #[test]
    fn title_matches_inside_window_as_without_it() {
        let convs = [
            timed_messages_conversation(
                &[("lunch plans", october(10, 12))],
                Some("flaky test tracker"),
            ),
            timed_messages_conversation(&[("the flaky test failed", october(10, 12))], None),
            timed_messages_conversation(
                &[("the flaky test failed", october(10, 12))],
                Some("flaky test tracker"),
            ),
        ];

        assert_eq!(
            agent_ranking(&convs, "flaky test", &window_on_october_10()),
            [2, 0, 1]
        );
        assert_eq!(
            agent_ranking(&convs, "flaky test", &TimeFilter::default()),
            [2, 0, 1]
        );
    }

    #[test]
    fn project_name_matches_inside_window_as_without_it() {
        let in_project = |text, project| Conversation {
            project_name: Some(project),
            ..timed_messages_conversation(&[(text, october(10, 12))], None)
        };
        let convs = [
            in_project("lunch plans", "rearview".to_owned()),
            in_project("the rearview list", "other".to_owned()),
        ];

        for window in [window_on_october_10(), TimeFilter::default()] {
            assert_eq!(
                agent_ranking(&convs, "rearview", &window),
                [0, 1],
                "the project name ranks above the body, window {window:?}"
            );
        }
    }

    #[test]
    fn session_active_after_window_ranks_by_its_last_message_inside_it() {
        let before_october_1_at_23 = TimeFilter {
            after: None,
            before: Some(october(1, 23).with_timezone(&crate::clock::Zone::System)),
        };
        let convs = [
            timed_messages_conversation(
                &[
                    ("one flaky test", october(1, 9)),
                    ("lunch plans", october(10, 22)),
                ],
                None,
            ),
            timed_messages_conversation(
                &[
                    ("the flaky test failed", october(1, 8)),
                    ("flaky again", october(1, 10)),
                ],
                None,
            ),
        ];

        assert_eq!(
            agent_ranking(&convs, "flaky test", &TimeFilter::default()),
            [0, 1]
        );
        assert_eq!(
            agent_ranking(&convs, "flaky test", &before_october_1_at_23),
            [1, 0]
        );
        assert_eq!(
            agent_ranking(&convs, "\"flaky test\"", &before_october_1_at_23),
            [1, 0]
        );
    }

    #[test]
    fn two_words_in_two_search_texts_dont_get_phrase_bonus() {
        let conv = with_agent_texts(
            timed_messages_conversation(&[("the build was flaky", october(10, 12))], None),
            &["test runs passed"],
            &[],
        );

        for window in [TimeFilter::default(), window_on_october_10()] {
            let texts = precompute_agent_search_text(std::slice::from_ref(&conv), &window);
            let searchable = &texts.searchable[0];
            let debug = score_text_debug(
                searchable,
                searchable.body_lower(),
                &["flaky", "test"],
                &["flaky test".to_owned()],
                october(10, 12),
                october(10, 23),
            )
            .expect("both words are in the body");
            let body = debug.fields.iter().find(|field| field.name == "body");

            assert_eq!(body.map(|field| field.adjacency_score), Some(0.0));
        }
    }

    #[test]
    fn search_matches_hyphenated_words() {
        let now = TestClock::start_local();
        let convs = vec![make_conv("main-worktree-fix discussion", now)];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "worktree fix", now);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn is_uuid_valid() {
        assert!(is_uuid("e7d318b1-4274-4ee2-a341-e94893b5df49"));
        assert!(is_uuid("00000000-0000-0000-0000-000000000000"));
        assert!(is_uuid("ABCDEF01-2345-6789-abcd-ef0123456789"));
    }

    #[test]
    fn is_uuid_invalid() {
        assert!(!is_uuid(""));
        assert!(!is_uuid("not-a-uuid"));
        assert!(!is_uuid("e7d318b1-4274-4ee2-a341")); // too short
        assert!(!is_uuid("e7d318b1-4274-4ee2-a341-e94893b5df49x")); // too long
        assert!(!is_uuid("e7d318b14274-4ee2-a341-e94893b5df49-")); // wrong grouping
        assert!(!is_uuid("g7d318b1-4274-4ee2-a341-e94893b5df49")); // non-hex char
    }

    #[test]
    fn is_uuid_with_whitespace() {
        assert!(is_uuid("  e7d318b1-4274-4ee2-a341-e94893b5df49  "));
    }

    #[test]
    fn uuid_matches_its_session_whatever_case_it_is_typed_in() {
        assert!(session_id_matches(
            "e7d318b1-4274-4ee2-a341-e94893b5df49",
            "E7D318B1-4274-4EE2-A341-E94893B5DF49"
        ));
        assert!(!session_id_matches(
            "e7d318b1-4274-4ee2-a341-e94893b5df49",
            "e7d318b1-4274-4ee2-a341-e94893b5df48"
        ));
    }

    /// OpenCode ids are base62, so a flipped letter is another id; a Pi id
    /// the user chose is whatever they typed.
    #[test]
    fn id_that_is_not_uuid_matches_only_itself() {
        assert!(session_id_matches(
            "ses_fdf25a01fffe5Xd4qwaJHrqnZy",
            "ses_fdf25a01fffe5Xd4qwaJHrqnZy"
        ));
        assert!(!session_id_matches(
            "ses_fdf25a01fffe5Xd4qwaJHrqnZy",
            "ses_fdf25a01fffe5xd4qwajhrqnzy"
        ));
        assert!(session_id_matches("custom_v1_id", "custom_v1_id"));
        assert!(!session_id_matches("custom_v1_id", "CUSTOM_V1_ID"));
    }

    #[test]
    fn uuid_is_looked_up_lowercased_and_any_other_id_as_typed() {
        assert_eq!(
            session_id_for_lookup("E7D318B1-4274-4EE2-A341-E94893B5DF49"),
            "e7d318b1-4274-4ee2-a341-e94893b5df49"
        );
        assert_eq!(
            session_id_for_lookup("ses_fdf25a01fffe5Xd4qwaJHrqnZy"),
            "ses_fdf25a01fffe5Xd4qwaJHrqnZy"
        );
    }

    #[test]
    fn search_matches_chinese_text_with_punctuation() {
        let now = TestClock::start_local();
        let convs = vec![make_conv(
            "\u{9000}\u{51FA}\u{7801} 143 \u{5C31}\u{662F} SIGTERM\u{FF0C}\u{5C5E}\u{4E8E}\u{9884}\u{671F}\u{884C}\u{4E3A}\u{3002}\u{5F53}\u{524D}\u{65B0}\u{8FDB}",
            now,
        )];
        let searchable = precompute_search_text(&convs);

        // Should match Chinese text across CJK punctuation boundaries
        let results = search(&convs, &searchable, "\u{5C5E}\u{4E8E}\u{9884}\u{671F}", now);
        assert_eq!(results.len(), 1);

        // Should match text before punctuation
        let results = search(&convs, &searchable, "\u{9000}\u{51FA}\u{7801}", now);
        assert_eq!(results.len(), 1);

        // Should match mixed Chinese and English
        let results = search(&convs, &searchable, "SIGTERM \u{9884}\u{671F}", now);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_matches_chinese_substring_within_token() {
        let now = TestClock::start_local();
        let convs = vec![make_conv(
            "\u{8FD9}\u{662F}\u{4E00}\u{4E2A}\u{6D4B}\u{8BD5}\u{4F1A}\u{8BDD}\u{5185}\u{5BB9}",
            now,
        )];
        let searchable = precompute_search_text(&convs);

        // Should find substring even without word boundaries
        let results = search(&convs, &searchable, "\u{6D4B}\u{8BD5}\u{4F1A}\u{8BDD}", now);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn cjk_punctuation_treated_as_separator() {
        assert_eq!(
            normalize_for_search("SIGTERM\u{FF0C}\u{5C5E}\u{4E8E}\u{9884}\u{671F}"),
            "sigterm \u{5C5E}\u{4E8E}\u{9884}\u{671F}"
        );
        assert_eq!(
            normalize_for_search("\u{884C}\u{4E3A}\u{3002}\u{5F53}\u{524D}"),
            "\u{884C}\u{4E3A} \u{5F53}\u{524D}"
        );
    }

    #[test]
    fn exact_project_match_beats_recent_body_mention() {
        let now = TestClock::start_local();
        let old_exact = make_conv_full(
            "discussion about agents config",
            Some("workmux/agents-config"),
            None,
            None,
            now - Duration::hours(22),
        );
        let new_incidental = make_conv_full(
            "updated agents and changed config files",
            Some("workmux/other-project"),
            None,
            None,
            now - Duration::hours(1),
        );
        let convs = vec![old_exact, new_incidental];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "agents-config", now);
        assert_eq!(results[0], 0, "exact project match should rank first");
    }

    #[test]
    fn title_match_beats_body_only() {
        let now = TestClock::start_local();
        let with_title = make_conv_full(
            "some body text about agents and config",
            None,
            Some("agents config setup"),
            None,
            now,
        );
        let body_only = make_conv_full(
            "discussed agents and config in detail agents config agents",
            None,
            None,
            None,
            now,
        );
        let convs = vec![with_title, body_only];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "agents config", now);
        assert_eq!(results[0], 0, "title match should rank higher");
    }

    #[test]
    fn repeated_term_beats_single_mention() {
        let now = TestClock::start_local();
        let repeated = make_conv_full(
            "config config config setup config again",
            None,
            None,
            None,
            now,
        );
        let single = make_conv_full("config was mentioned once here", None, None, None, now);
        let convs = vec![repeated, single];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "config", now);
        assert_eq!(results[0], 0, "repeated mentions should score higher");
    }

    #[test]
    fn adjacent_terms_beat_separated() {
        let now = TestClock::start_local();
        let adjacent = make_conv_full("the agents config is important", None, None, None, now);
        let separated = make_conv_full(
            "the agents did something and later we changed config",
            None,
            None,
            None,
            now,
        );
        let convs = vec![adjacent, separated];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "agents config", now);
        assert_eq!(results[0], 0, "adjacent terms should score higher");
    }

    #[test]
    fn adjacency_detected_inside_markdown_bold() {
        // Markdown punctuation (`*`, parens, dots) should be treated as a
        // word boundary for both prefix matching and adjacency detection,
        // so `**media pipeline**` scores the same as `media pipeline`.
        let now = TestClock::start_local();
        let bolded = make_conv_full("the **media pipeline** is the gap.", None, None, None, now);
        let plain_separated = make_conv_full(
            "media is mentioned. then later pipeline is mentioned separately.",
            None,
            None,
            None,
            now,
        );
        let convs = vec![bolded, plain_separated];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "media pipeline", now);
        assert_eq!(
            results[0], 0,
            "adjacency in **media pipeline** must beat distant terms"
        );
    }

    #[test]
    fn prefix_match_after_markdown_punctuation() {
        // Word starting after `*`, `(`, `:` etc. should still count toward
        // prefix matches — they're word boundaries, not just whitespace.
        let now = TestClock::start_local();
        let convs = vec![make_conv("look at *media* and (pipeline) and `media`", now)];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "media pipeline", now);
        assert_eq!(
            results.len(),
            1,
            "media and pipeline after punctuation must match"
        );
    }

    #[test]
    fn freshness_does_not_overpower_relevance() {
        let now = TestClock::start_local();
        // Old but highly relevant (project name match + body mentions)
        let old_relevant = make_conv_full(
            "agents config agents config agents config",
            Some("workmux/agents-config"),
            Some("agents config"),
            None,
            now - Duration::days(7),
        );
        // Brand new but barely relevant (single mention in body only)
        let new_weak = make_conv_full(
            "something about config in passing",
            Some("workmux/unrelated"),
            None,
            None,
            now - Duration::minutes(5),
        );
        let convs = vec![old_relevant, new_weak];
        let searchable = precompute_search_text(&convs);
        let results = search(&convs, &searchable, "agents config", now);
        assert_eq!(results[0], 0, "strong relevance should beat freshness");
    }
}
